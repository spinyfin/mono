//! Remote-spawn planning + transport seam (Phase 3 follow-up, PR 1 of
//! the remote-SSH-dispatch stack).
//!
//! This module holds the *pure, engine-collaborator-free* half of the
//! remote spawn: how the wrapper command is composed, where the
//! forwarded events socket lives on the remote, how the wrapper's
//! sentinel exit codes map onto the failure-reason taxonomy, and the
//! `ssh -O forward` orchestration that opens the events tunnel and
//! launches the (detached) worker.
//!
//! It deliberately does **not** know about `WorkDb`, `RuntimeConfig`,
//! the events-socket path, the worker registry, or the live-status
//! surface — wiring those into `SshHostAdapter::spawn_worker` is PR 2 of
//! the stack. Keeping this layer pure means the whole remote launch
//! path is exercised in-process against a stubbed transport
//! ([`SshExec`]), so CI never depends on a live remote.
//!
//! ## Why a [`SshExec`] seam
//!
//! `SshTransport` shells out to real `ssh`. To test the orchestration
//! (forward setup, command shape, exit-code mapping, forward teardown
//! on failure) we abstract just the three transport operations the
//! launch needs behind a trait that `SshTransport` implements and a
//! test fake also implements. The trait is intentionally narrow — it is
//! not a general transport abstraction, only the surface the spawn
//! orchestration touches.
//!
//! ## ControlMaster reuse
//!
//! [`SshExec::add_reverse_unix_forward`] / `cancel_reverse_unix_forward`
//! are `ssh -O forward` / `-O cancel` against the existing master, and
//! the worker launch is one more `ssh` over the same `ControlPath`. No
//! parallel SSH session is opened for events vs. exec — they share the
//! one multiplex, per the task's `ControlMaster`-reuse requirement.

use anyhow::{Result, anyhow};
use async_trait::async_trait;

use crate::host_adapter::{WORKER_LOG_TAIL_BYTES, remote_worker_log_path};
use crate::ssh_transport::{SshOutput, SshTransport};

// ── Failure-reason taxonomy (matches the wrapper sentinels) ───────────────────

/// `exit 78` (EX_CONFIG): the wrapper's env contract was not satisfied
/// (missing var, workspace path absent). An engine bug, surfaced so it
/// is not silently swallowed.
pub const REASON_WRAPPER_MISCONFIGURED: &str = "host_wrapper_misconfigured";
/// `exit 79`: the resolved driver binary was not found on the remote PATH.
pub const REASON_MISSING_DRIVER: &str = "host_missing_driver";
/// `exit 80`: `cube` not found on the remote PATH.
pub const REASON_MISSING_CUBE: &str = "host_missing_cube";
/// `exit 81`: `gh` not found on the remote PATH.
pub const REASON_MISSING_GH: &str = "host_missing_gh";
/// `exit 82`: `boss-event` not found on the remote PATH. Without the shim
/// the worker runs but every hook is a no-op, so the engine never learns
/// the run started, never records a transcript path, and never sees the
/// `Stop` that drives completion — a worker that does its job and reports
/// nothing. Preflighted by the wrapper so that becomes a named launch
/// failure rather than a silent one.
pub const REASON_MISSING_BOSS_EVENT: &str = "host_missing_boss_event";
/// `exit 83`: the detached supervisor failed to publish the direct worker
/// PID before the wrapper's bounded handshake deadline.
pub const REASON_WORKER_PID_UNPUBLISHED: &str = "host_worker_pid_unpublished";
/// Any other non-zero wrapper exit, or a failure to even establish the
/// events forward before launch.
pub const REASON_WORKER_LAUNCH_FAILED: &str = "worker_launch_failed";
/// The wrapper backgrounded the worker and exited 0, but the worker
/// process was already gone a moment later — it launched then died
/// immediately (bad auth, missing config, an instant crash). Without the
/// post-launch liveness ack this looked like a successful spawn: the run
/// parked in `waiting_human` forever and its cube lease/workspace
/// stranded with no terminal event and no redispatch (the anaplian
/// failure-mode B). Reported as a terminal launch failure so the
/// coordinator releases the lease and redispatches.
pub const REASON_WORKER_DIED_IMMEDIATELY: &str = "worker_died_immediately";

// ── Post-launch liveness ack ──────────────────────────────────────────────────

/// How long to let the freshly-`nohup`'d worker settle before the
/// liveness re-probe. Long enough to catch a worker that dies on
/// startup, short enough that dispatch latency stays negligible and the
/// probe finishes well inside the transport's per-command timeout.
const WORKER_LIVENESS_SETTLE_SECS: u64 = 2;

/// Sentinels the liveness probe echoes so we never mistake arbitrary
/// remote shell noise for a verdict.
const LIVENESS_ALIVE_SENTINEL: &str = "BOSS_WORKER_ALIVE";
const LIVENESS_DEAD_SENTINEL: &str = "BOSS_WORKER_DEAD";

/// Line appended by the detached wrapper supervisor after the worker exits.
pub(crate) const WORKER_EXIT_STATUS_PREFIX: &str = "boss-remote-run: worker exited with status=";

/// Outcome of classifying the wrapper's exit status. `Launched` means
/// the wrapper validated its contract and backgrounded the worker; it
/// does **not** mean the worker finished (the worker runs detached and
/// its lifecycle is driven by hook events over the forwarded socket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrapperLaunch {
    /// Wrapper backgrounded the worker successfully (`exit 0`).
    Launched,
    /// Wrapper or SSH reported failure; this alone does not prove no worker
    /// exists. The string classifies the diagnostic, not cleanup safety.
    Failed(&'static str),
}

/// Map a wrapper exit code onto the launch outcome. The sentinel codes
/// (78–83) are the wrapper's documented contract; anything else is an
/// opaque launch failure.
pub fn classify_wrapper_exit(code: i32) -> WrapperLaunch {
    match code {
        0 => WrapperLaunch::Launched,
        78 => WrapperLaunch::Failed(REASON_WRAPPER_MISCONFIGURED),
        79 => WrapperLaunch::Failed(REASON_MISSING_DRIVER),
        80 => WrapperLaunch::Failed(REASON_MISSING_CUBE),
        81 => WrapperLaunch::Failed(REASON_MISSING_GH),
        82 => WrapperLaunch::Failed(REASON_MISSING_BOSS_EVENT),
        83 => WrapperLaunch::Failed(REASON_WORKER_PID_UNPUBLISHED),
        _ => WrapperLaunch::Failed(REASON_WORKER_LAUNCH_FAILED),
    }
}

// ── Events socket path on the remote ──────────────────────────────────────────

/// Path of the forwarded events socket on the *remote* host. The engine
/// requests `ssh -R <this>:<engine events.sock>`; the wrapper hands this
/// path to the worker as `BOSS_EVENTS_SOCKET`, so the `boss-event` shim
/// writes to what looks like a local socket and the bytes tunnel back.
///
/// Keyed by run id so concurrent remote runs on the same host never
/// collide on the socket path. The run id is sanitized to the safe
/// filename charset (run ids are `exec_*` / `run_*`, already safe, but
/// we defend against anything else).
pub fn remote_events_socket_path(run_id: &str) -> String {
    format!(
        "/tmp/boss-events-{}.sock",
        crate::ssh_transport::sanitize_for_path(run_id)
    )
}

// ── Remote command composition ────────────────────────────────────────────────

/// Everything needed to compose the `env … wrapper` argv the engine
/// runs on the remote. All fields are plain owned data — the caller
/// (PR 2's `spawn_worker`) fills them from the execution + lease.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RemoteSpawnPlan {
    /// Engine-assigned run id. Spliced into every hook payload by the
    /// shim (`_boss_run_id`) for correlation.
    pub run_id: String,
    /// Cube lease id (already leased by the engine before launch).
    pub lease_id: String,
    /// Absolute workspace path on the remote.
    pub workspace_path: String,
    /// Repo origin URL (informational for the worker).
    pub repo_remote_url: Option<String>,
    /// Forwarded events-socket path on the remote (from
    /// [`remote_events_socket_path`]).
    pub events_socket_path: String,
    /// Absolute remote path of the wrapper (`~/.boss-remote/bin/boss-remote-run`).
    pub wrapper_path: String,
    /// Agent-driver binary the remote wrapper must exec (e.g. `claude`,
    /// `codex`, `grok`). Comes from the execution's resolved driver
    /// descriptor — never a hardcoded default. Required so a row
    /// allocated to one driver cannot silently run as another.
    pub driver_binary: String,
    /// Shell command rendered by the resolved driver's `spawn_invocation`.
    /// It must be a single command suitable for `exec`: the wrapper uses
    /// that form so its published worker PID is the driver's PID, not an
    /// intermediate shell. The wrapper executes it after applying `driver_env`, so
    /// local and remote launches share one source of truth for argv shaping.
    pub driver_command: String,
    /// Shell statements rendering the resolved driver's environment
    /// directives, in order, before [`Self::driver_command`] runs.
    pub driver_env: String,
    /// Designated structured-output payload kind for this run. The remote
    /// wrapper resolves the actual path from its own temp directory and
    /// exports it as `BOSS_STRUCTURED_OUTPUT` before starting the driver.
    pub structured_output_kind: Option<String>,
    /// The PR URL artifact is always requested for implementation prompts.
    /// The remote wrapper resolves and exports it independently because it
    /// can coexist with the designated structured-output payload.
    pub pr_url_output: bool,
    /// Runtime `worker_shell_single_registration` kill switch for the remote
    /// shell hooks installed by the process registrar.
    pub worker_shell_single_registration: bool,
}

/// Compose the remote command as an argv vector: an `env VAR=val …`
/// prefix that sets the wrapper's contract, then the wrapper path. The
/// vector is logical tokens; the transport is responsible for quoting
/// each one for the remote shell.
pub fn build_remote_command(plan: &RemoteSpawnPlan) -> Vec<String> {
    let script = crate::ssh_transport::shell_quote(boss_worker_processes::SCRIPT.as_str());
    let driver_command = format!(
        "python3 -c {script} --exec {script} {}",
        crate::ssh_transport::shell_quote(&plan.driver_command)
    );
    let mut argv = vec![
        "env".to_owned(),
        format!(
            "{}={}",
            boss_worker_processes::SINGLE_REGISTRATION_ENV,
            if plan.worker_shell_single_registration {
                "1"
            } else {
                "0"
            }
        ),
        format!("BOSS_RUN_ID={}", plan.run_id),
        format!("BOSS_EVENTS_SOCKET={}", plan.events_socket_path),
        format!("BOSS_LEASE_ID={}", plan.lease_id),
        format!("BOSS_WORKSPACE={}", plan.workspace_path),
        format!("BOSS_DRIVER={}", plan.driver_binary),
        format!("BOSS_DRIVER_COMMAND={driver_command}"),
        format!("BOSS_DRIVER_ENV={}", plan.driver_env),
    ];
    if let Some(url) = &plan.repo_remote_url {
        argv.push(format!("BOSS_REPO_REMOTE_URL={url}"));
    }
    if let Some(kind) = &plan.structured_output_kind {
        argv.push(format!("BOSS_STRUCTURED_OUTPUT_KIND={kind}"));
    }
    if plan.pr_url_output {
        argv.push("BOSS_PR_URL_OUTPUT=1".to_owned());
    }
    argv.push(plan.wrapper_path.clone());
    argv
}

/// Parse `pid=<n>` out of the wrapper's `boss-remote-run: starting …`
/// stderr line so the engine can persist `work_runs.remote_pid`.
pub fn parse_remote_pid(stderr: &str) -> Option<i64> {
    for line in stderr.lines() {
        if let Some(idx) = line.find("pid=") {
            let digits: String = line[idx + 4..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return digits.parse().ok();
            }
        }
    }
    None
}

// ── Transport seam ────────────────────────────────────────────────────────────

/// The narrow slice of transport operations the remote launch needs.
/// Implemented by [`SshTransport`] (real) and by a fake in tests so the
/// orchestration runs in-process.
#[async_trait]
pub trait SshExec: Send + Sync {
    /// Stable host id (for logging / outcome detail).
    fn host_id(&self) -> &str;
    /// Run a command on the remote over the master, capturing output.
    async fn run(&self, argv: &[&str]) -> Result<SshOutput>;
    /// Like [`run`](Self::run), but any `argv` element that is a
    /// home-relative remote path (starts with `~/`) keeps its
    /// tilde-expansion instead of being fully quoted. Use only when an
    /// element is known to be an engine-constructed remote path — e.g.
    /// the wrapper binary path in the launch command — never for
    /// arbitrary free text. See
    /// [`SshTransport::run_with_remote_paths`](crate::ssh_transport::SshTransport::run_with_remote_paths).
    async fn run_with_remote_paths(&self, argv: &[&str]) -> Result<SshOutput> {
        self.run(argv).await
    }
    /// Run a pre-composed shell script on the remote over the master,
    /// passed as a single un-quoted argument so the remote shell
    /// evaluates its own `&&`/`|`/redirects/quoting. See
    /// [`SshTransport::run_shell`] for the full quoting contract.
    async fn run_shell(&self, script: &str) -> Result<SshOutput>;
    /// Copy a staged private file over the existing SSH master.
    async fn scp_push(&self, _local: &std::path::Path, _remote: &str) -> Result<SshOutput> {
        anyhow::bail!("file shipping is not supported by this transport")
    }
    /// `ssh -O forward -R remote:local` over the master.
    async fn add_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput>;
    /// `ssh -O cancel -R remote:local` over the master.
    async fn cancel_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput>;
}

#[async_trait]
impl SshExec for SshTransport {
    async fn scp_push(&self, local: &std::path::Path, remote: &str) -> Result<SshOutput> {
        SshTransport::scp_push(self, local, remote).await
    }

    fn host_id(&self) -> &str {
        &self.host_id
    }
    async fn run(&self, argv: &[&str]) -> Result<SshOutput> {
        SshTransport::run(self, argv).await
    }
    async fn run_with_remote_paths(&self, argv: &[&str]) -> Result<SshOutput> {
        SshTransport::run_with_remote_paths(self, argv).await
    }
    async fn run_shell(&self, script: &str) -> Result<SshOutput> {
        SshTransport::run_shell(self, script).await
    }
    async fn add_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput> {
        SshTransport::add_reverse_unix_forward(self, remote_socket, local_socket).await
    }
    async fn cancel_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput> {
        SshTransport::cancel_reverse_unix_forward(self, remote_socket, local_socket).await
    }
}

// ── Orchestration ─────────────────────────────────────────────────────────────

/// Evidence about whether staged input may still have a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputCleanup {
    NoProcess,
    ConfirmedDead,
    MayBeLive,
}

/// Context on a [`perform_remote_launch`] error raised before the wrapper was
/// run, so no worker can exist. An error without it is ambiguous.
#[derive(Debug, thiserror::Error)]
#[error("remote launch failed before the wrapper ran")]
pub struct BeforeWrapper;

/// Result of [`perform_remote_launch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLaunchOutcome {
    /// Only pre-process failures and confirmed worker death permit immediate cleanup.
    pub input_cleanup: InputCleanup,
    /// True when launch was acknowledged and no immediate death was confirmed.
    /// False does not prove that no remote worker exists.
    pub launched: bool,
    /// Failure-reason taxonomy string when `launched` is false.
    pub failure_reason: Option<&'static str>,
    /// Worker pid on the remote, parsed from the wrapper handshake.
    pub remote_pid: Option<i64>,
    /// Human-readable detail (stderr / exit) for diagnostics.
    pub detail: Option<String>,
}

/// Open the events tunnel and launch the detached remote worker.
///
/// Sequence (all over the one master multiplex):
/// 1. `rm -f` any stale remote events socket so `-O forward` can bind
///    (handles the "no stale socket left behind" requirement on the
///    remote side, and lets engine restart re-establish cleanly).
/// 2. `ssh -O forward -R <remote sock>:<engine sock>` — the events tunnel.
/// 3. Run the wrapper, which validates its contract and backgrounds the
///    worker (`nohup`), returning quickly.
/// 4. On wrapper failure, cancel the forward we just opened so it does
///    not leak, and map the sentinel exit to a failure reason.
///
/// The worker is detached (the wrapper's `nohup` + the engine not
/// holding the launch ssh open), so it survives the engine restarting;
/// its completion is driven later by the `Stop` hook over the forwarded
/// socket — not by this function blocking on the worker.
pub async fn perform_remote_launch(
    exec: &dyn SshExec,
    plan: &RemoteSpawnPlan,
    engine_events_socket: &str,
) -> Result<RemoteLaunchOutcome> {
    // 1. Clear any stale remote socket from a previous run / crash.
    let _ = exec
        .run(&["rm", "-f", plan.events_socket_path.as_str()])
        .await
        .map_err(|error| error.context(BeforeWrapper))?;

    // 2. Establish the events forward over the master.
    let fwd = exec
        .add_reverse_unix_forward(&plan.events_socket_path, engine_events_socket)
        .await
        .map_err(|error| error.context(BeforeWrapper))?;
    if !fwd.success() {
        return Ok(RemoteLaunchOutcome {
            input_cleanup: InputCleanup::NoProcess,
            launched: false,
            failure_reason: Some(REASON_WORKER_LAUNCH_FAILED),
            remote_pid: None,
            detail: Some(non_empty_detail(&fwd, "events forward failed")),
        });
    }

    // 3. Launch the (detached) worker. The last argv element is the
    //    engine-constructed `~/.boss-remote/bin/...` wrapper path, so this
    //    must go through the remote-path-aware quoting to tilde-expand.
    let argv = build_remote_command(plan);
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = exec.run_with_remote_paths(&argv_refs).await?;

    match classify_wrapper_exit(out.status) {
        WrapperLaunch::Launched => {
            let remote_pid = parse_remote_pid(&out.stderr);
            // Liveness ack. Wrapper `exit 0` only means it `nohup`'d the
            // worker — NOT that the worker survived. Re-probe the reported
            // pid so a worker that died on startup produces a terminal
            // failure (→ lease release + redispatch upstream) instead of a
            // phantom `waiting_human` run holding a leaked lease.
            if let Some(pid) = remote_pid {
                match probe_worker_liveness(exec, pid, WORKER_LIVENESS_SETTLE_SECS).await {
                    // Alive after the settle — a genuine launch.
                    Ok(true) => {}
                    // Provably gone: tear down the forward we opened and
                    // report a terminal launch failure.
                    Ok(false) => {
                        // The forward and SSH master are still live here, so
                        // recover the worker's own final output before the
                        // terminal failure tears them down. Failure to capture
                        // is diagnostic only: the liveness result remains the
                        // finding and is never masked by this extra command.
                        let worker_detail = match capture_worker_death_log(exec, &plan.workspace_path).await {
                            Ok(log) if log.trim().is_empty() => "worker log capture was empty".to_owned(),
                            Ok(log) => {
                                let exit_status = parse_worker_exit_status(&log)
                                    .map(|status| format!("worker-reported exit status {status}"))
                                    .unwrap_or_else(|| "worker exit status was not recorded".to_owned());
                                format!("{exit_status}; worker log tail (up to {WORKER_LOG_TAIL_BYTES} bytes):\n{log}")
                            }
                            Err(err) => format!("worker log capture failed: {err:#}"),
                        };
                        let _ = exec
                            .cancel_reverse_unix_forward(&plan.events_socket_path, engine_events_socket)
                            .await;
                        return Ok(RemoteLaunchOutcome {
                            input_cleanup: InputCleanup::ConfirmedDead,
                            launched: false,
                            failure_reason: Some(REASON_WORKER_DIED_IMMEDIATELY),
                            remote_pid: Some(pid),
                            detail: Some(format!(
                                "worker pid {pid} was not alive {WORKER_LIVENESS_SETTLE_SECS}s after launch \
                                 (measured by liveness probe); {worker_detail}",
                            )),
                        });
                    }
                    // Probe round-trip failed — inconclusive. Keep the
                    // launch (never fail a healthy spawn on a probe
                    // hiccup); the periodic remote-lease reconciler
                    // re-checks liveness and reaps a truly-dead worker.
                    Err(err) => {
                        tracing::warn!(
                            host_id = exec.host_id(),
                            worker_pid = pid,
                            error = %format!("{err:#}"),
                            "remote spawn: post-launch worker liveness probe was inconclusive; \
                             keeping the launch (reconciler will re-check)",
                        );
                    }
                }
            }
            Ok(RemoteLaunchOutcome {
                input_cleanup: InputCleanup::MayBeLive,
                launched: true,
                failure_reason: None,
                remote_pid,
                detail: None,
            })
        }
        WrapperLaunch::Failed(reason) => {
            // 4. Don't leak the forward when the launch itself failed.
            let _ = exec
                .cancel_reverse_unix_forward(&plan.events_socket_path, engine_events_socket)
                .await;
            Ok(RemoteLaunchOutcome {
                input_cleanup: if (78..=82).contains(&out.status) {
                    InputCleanup::NoProcess
                } else {
                    InputCleanup::MayBeLive
                },
                launched: false,
                failure_reason: Some(reason),
                remote_pid: None,
                detail: Some(non_empty_detail(&out, "wrapper exited non-zero")),
            })
        }
    }
}

/// Tear down a remote worker after spawn confirmation times out.
///
/// Always cancels the reverse events forward. The owning host verifies inherited
/// execution identity and process birth time before TERM/KILL, including detached
/// descendants. A stale handshake PID or worker.pid is never signal authority.
pub async fn reap_failed_remote_turn(
    exec: &dyn SshExec,
    run_id: &str,
    _remote_pid: Option<i64>,
    workspace_path: &str,
    events_socket_path: &str,
    engine_events_socket: &str,
) {
    let cleanup = exec
        .run(&[
            "python3",
            "-c",
            boss_worker_processes::SCRIPT.as_str(),
            "BOSS_RUN_ID",
            run_id,
            workspace_path,
        ])
        .await;
    match cleanup {
        Ok(output) if output.success() => {
            match serde_json::from_str::<boss_worker_processes::Cleanup>(&output.stdout) {
                Ok(result) => {
                    result.report(run_id);
                    if !result.remaining.is_empty() {
                        tracing::error!(run_id, host_id = exec.host_id(), remaining = ?result.remaining,
                            "remote worker processes survived cleanup; workspace must remain protected");
                    }
                }
                Err(err) => tracing::error!(run_id, host_id = exec.host_id(), %err,
                    "remote worker cleanup returned invalid evidence; lease recovery must confirm occupancy"),
            }
        }
        result => tracing::error!(
            run_id,
            host_id = exec.host_id(),
            ?result,
            "remote worker process cleanup failed; lease recovery must confirm occupancy"
        ),
    }
    let _ = exec
        .cancel_reverse_unix_forward(events_socket_path, engine_events_socket)
        .await;
}

pub(crate) async fn read_worker_pid_path(exec: &dyn SshExec, path: &str) -> Option<i64> {
    let out = exec.run(&["cat", "--", path]).await.ok()?;
    if !out.success() {
        return None;
    }
    parse_published_worker_pid(&out.stdout)
}

/// Parse a single pid from the wrapper's `worker.pid` file (or one line of
/// an environ-scan listing). Rejects 0/1 and any non-integer payload.
fn parse_published_worker_pid(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pid: i64 = trimmed.parse().ok()?;
    (pid > 1).then_some(pid)
}

/// Read a bounded tail of the remote worker log after a liveness probe proves
/// the worker is gone. Unlike the transcript helper's normal UX path, a
/// missing log is reported as a capture failure here: an immediate-death error
/// must say whether the engine successfully observed worker output.
async fn capture_worker_death_log(exec: &dyn SshExec, workspace_path: &str) -> Result<String> {
    let path = remote_worker_log_path(workspace_path);
    let command = crate::remote_transcript::remote_tail_command(&path, WORKER_LOG_TAIL_BYTES);
    let out = exec.run_shell(&command).await?;
    if out.success() {
        return Ok(out.stdout);
    }
    let detail = if out.stderr.trim().is_empty() {
        format!("exit {}", out.status)
    } else {
        format!("exit {}: {}", out.status, out.stderr.trim())
    };
    Err(anyhow!("tailing {path} on host {} failed: {detail}", exec.host_id()))
}

/// Extract the status the remote wrapper's detached supervisor wrote after the
/// worker stopped. Treat malformed/missing markers as absent rather than
/// inventing a status.
fn parse_worker_exit_status(log: &str) -> Option<i32> {
    log.rmatch_indices(WORKER_EXIT_STATUS_PREFIX)
        .next()
        .and_then(|(index, _)| {
            log[index + WORKER_EXIT_STATUS_PREFIX.len()..]
                .lines()
                .next()
                .and_then(|status| status.trim().parse().ok())
        })
}
/// Re-probe a just-launched remote worker's liveness over the master.
///
/// Runs one remote shell that settles for `settle_secs`, then `kill -0`s
/// the worker pid and echoes an unambiguous sentinel — so a dead worker
/// (`Ok(false)`) is distinguished from a live one (`Ok(true)`) without
/// re-parsing arbitrary shell output. A transport failure (the ssh probe
/// itself failing to run) surfaces as `Err`; callers treat that as
/// inconclusive rather than proof of death, so a probe hiccup never
/// falsely reaps a healthy worker.
///
/// Reused by the periodic remote-lease reconciler
/// ([`crate::remote_lease_reconcile`]) with `settle_secs = 0` to check
/// whether a still-`waiting_human` remote worker's process is alive.
pub(crate) async fn probe_worker_liveness(exec: &dyn SshExec, worker_pid: i64, settle_secs: u64) -> Result<bool> {
    // `worker_pid` is an integer parsed from the wrapper handshake, so it
    // carries no shell metacharacters — interpolating it is safe.
    let script = format!(
        "sleep {settle_secs}; if kill -0 {worker_pid} 2>/dev/null; then echo {LIVENESS_ALIVE_SENTINEL}; \
         else echo {LIVENESS_DEAD_SENTINEL}; fi"
    );
    let out = exec.run_shell(&script).await?;
    anyhow::ensure!(out.success(), "worker liveness probe failed with status {}", out.status);
    if out.stdout.contains(LIVENESS_ALIVE_SENTINEL) {
        Ok(true)
    } else if out.stdout.contains(LIVENESS_DEAD_SENTINEL) {
        Ok(false)
    } else {
        // Neither sentinel present — the probe shell itself misbehaved
        // (no `sh`, output swallowed, …). Inconclusive: surface as an
        // error so the caller keeps the launch and the reconciler
        // adjudicates later, rather than reaping on a mangled probe.
        Err(anyhow!(
            "worker liveness probe returned no sentinel (status {}, stderr {:?})",
            out.status,
            out.stderr.trim()
        ))
    }
}

/// Re-establish the reverse events-socket forward for a remote run
/// whose worker is still alive but whose forward died with the engine
/// (engine restart / `ControlMaster` loss).
///
/// This is the reattach analogue of steps 1–2 of [`perform_remote_launch`]:
/// it does **not** relaunch the worker (the detached `nohup`'d worker is
/// still running on the remote), it only restores the tunnel its hook
/// events flow through. Sequence over the (freshly re-opened) master:
///
/// 1. `rm -f` the stale remote socket so `-O forward` can re-bind it —
///    the old forward's socket file lingers after the master that owned
///    it exited.
/// 2. `ssh -O forward -R <remote sock>:<engine sock>`.
///
/// Returns `Ok(true)` when the forward came up, `Ok(false)` with the
/// forward's stderr surfaced by the caller when it did not. Errors only
/// on a transport failure (the ssh subprocess itself failing to run).
pub async fn reestablish_events_forward(
    exec: &dyn SshExec,
    remote_events_socket: &str,
    engine_events_socket: &str,
) -> Result<RemoteLaunchOutcome> {
    // 1. Clear the stale socket left behind by the dead master.
    let _ = exec.run(&["rm", "-f", remote_events_socket]).await?;

    // 2. Re-open the forward over the new master.
    let fwd = exec
        .add_reverse_unix_forward(remote_events_socket, engine_events_socket)
        .await?;
    if fwd.success() {
        Ok(RemoteLaunchOutcome {
            input_cleanup: InputCleanup::MayBeLive,
            launched: true,
            failure_reason: None,
            remote_pid: None,
            detail: None,
        })
    } else {
        Ok(RemoteLaunchOutcome {
            input_cleanup: InputCleanup::MayBeLive,
            launched: false,
            failure_reason: Some(REASON_WORKER_LAUNCH_FAILED),
            remote_pid: None,
            detail: Some(non_empty_detail(&fwd, "events forward re-establish failed")),
        })
    }
}

/// Prefer the command's stderr (trimmed) for the failure detail; fall
/// back to a synthetic `exit N` string so the detail is never empty.
fn non_empty_detail(out: &SshOutput, fallback: &str) -> String {
    let stderr = out.stderr.trim();
    if !stderr.is_empty() {
        stderr.to_owned()
    } else {
        format!("{fallback} (exit {})", out.status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // ── Pure helpers ─────────────────────────────────────────────────────────

    #[test]
    fn remote_events_socket_path_is_run_scoped() {
        assert_eq!(
            remote_events_socket_path("exec_18b4_8a"),
            "/tmp/boss-events-exec_18b4_8a.sock",
        );
        // Every char outside [A-Za-z0-9_-] is mapped to `_`, so a `..`
        // path-traversal attempt is neutralised (both the slashes AND the
        // dots collapse to underscores) and the socket path is unambiguous.
        assert_eq!(
            remote_events_socket_path("run/../etc"),
            "/tmp/boss-events-run____etc.sock",
        );
    }

    #[test]
    fn classify_wrapper_exit_maps_every_sentinel() {
        assert_eq!(classify_wrapper_exit(0), WrapperLaunch::Launched);
        assert_eq!(
            classify_wrapper_exit(78),
            WrapperLaunch::Failed(REASON_WRAPPER_MISCONFIGURED)
        );
        assert_eq!(classify_wrapper_exit(79), WrapperLaunch::Failed(REASON_MISSING_DRIVER));
        assert_eq!(classify_wrapper_exit(80), WrapperLaunch::Failed(REASON_MISSING_CUBE));
        assert_eq!(classify_wrapper_exit(81), WrapperLaunch::Failed(REASON_MISSING_GH));
        assert_eq!(
            classify_wrapper_exit(82),
            WrapperLaunch::Failed(REASON_MISSING_BOSS_EVENT)
        );
        assert_eq!(
            classify_wrapper_exit(83),
            WrapperLaunch::Failed(REASON_WORKER_PID_UNPUBLISHED)
        );
        assert_eq!(
            classify_wrapper_exit(1),
            WrapperLaunch::Failed(REASON_WORKER_LAUNCH_FAILED)
        );
        assert_eq!(
            classify_wrapper_exit(137),
            WrapperLaunch::Failed(REASON_WORKER_LAUNCH_FAILED)
        );
    }

    #[test]
    fn build_remote_command_includes_required_env_and_wrapper_last() {
        let plan = RemoteSpawnPlan {
            run_id: "run-1".into(),
            lease_id: "lease-1".into(),
            workspace_path: "/ws/mono-agent-007".into(),
            repo_remote_url: Some("git@example.com:me/mono.git".into()),
            events_socket_path: "/tmp/boss-events-run-1.sock".into(),
            wrapper_path: "~/.boss-remote/bin/boss-remote-run".into(),
            driver_binary: "codex".into(),
            driver_command: "python3 -I .codex/initial-prompt.py codex -m gpt-6-astra".into(),
            driver_env: "export CODEX_HOME='/tmp/codex'; ".into(),
            structured_output_kind: Some("review-result".into()),
            pr_url_output: true,
            worker_shell_single_registration: true,
        };
        let argv = build_remote_command(&plan);
        assert_eq!(argv[0], "env");
        assert!(argv.contains(&"BOSS_RUN_ID=run-1".to_owned()));
        assert!(argv.contains(&"BOSS_EVENTS_SOCKET=/tmp/boss-events-run-1.sock".to_owned()));
        assert!(argv.contains(&"BOSS_LEASE_ID=lease-1".to_owned()));
        assert!(argv.contains(&"BOSS_WORKSPACE=/ws/mono-agent-007".to_owned()));
        assert!(argv.contains(&"BOSS_DRIVER=codex".to_owned()));
        assert!(argv.iter().any(|arg| arg.starts_with("BOSS_DRIVER_COMMAND=python3 -c ")
            && arg.contains("--exec")
            && arg.contains(&plan.driver_command)));
        assert!(
            argv.iter()
                .any(|arg| arg.starts_with("BOSS_DRIVER_ENV=export CODEX_HOME"))
        );
        assert!(argv.contains(&"BOSS_REPO_REMOTE_URL=git@example.com:me/mono.git".to_owned()));
        assert!(argv.contains(&"BOSS_STRUCTURED_OUTPUT_KIND=review-result".to_owned()));
        assert!(argv.contains(&"BOSS_PR_URL_OUTPUT=1".to_owned()));
        // The wrapper path is always the final token.
        assert_eq!(argv.last().unwrap(), "~/.boss-remote/bin/boss-remote-run");
    }

    #[test]
    fn build_remote_command_omits_optional_env_when_absent() {
        let plan = RemoteSpawnPlan {
            run_id: "run-2".into(),
            lease_id: "lease-2".into(),
            workspace_path: "/ws".into(),
            repo_remote_url: None,
            events_socket_path: "/tmp/s.sock".into(),
            wrapper_path: "wrapper".into(),
            driver_binary: "claude".into(),
            driver_command: "python3 -I .claude/initial-prompt.py claude --model opus".into(),
            driver_env: "unset ANTHROPIC_API_KEY; ".into(),
            structured_output_kind: None,
            pr_url_output: false,
            worker_shell_single_registration: true,
        };
        let argv = build_remote_command(&plan);
        assert!(!argv.iter().any(|a| a.starts_with("BOSS_REPO_REMOTE_URL=")));
        assert!(!argv.iter().any(|a| a.starts_with("BOSS_STRUCTURED_OUTPUT_KIND=")));
        assert!(!argv.iter().any(|a| a.starts_with("BOSS_PR_URL_OUTPUT=")));
        // Driver is required — always present even when optionals are not.
        assert!(argv.contains(&"BOSS_DRIVER=claude".to_owned()));
    }

    #[test]
    fn parse_remote_pid_reads_handshake_line() {
        let stderr = "boss-remote-run: starting run_id=run-1 version=eng-abc pid=43117\n";
        assert_eq!(parse_remote_pid(stderr), Some(43117));
        assert_eq!(parse_remote_pid("no pid here\n"), None);
        // Trailing non-digits after the number are ignored.
        assert_eq!(parse_remote_pid("x pid=12 done"), Some(12));
    }

    #[test]
    fn parse_worker_exit_status_reads_the_final_supervisor_marker() {
        assert_eq!(
            parse_worker_exit_status(&format!(
                "starting worker\n{WORKER_EXIT_STATUS_PREFIX}17\n{WORKER_EXIT_STATUS_PREFIX}2\n"
            )),
            Some(2)
        );
        assert_eq!(parse_worker_exit_status("worker output without a marker\n"), None);
        assert_eq!(
            parse_worker_exit_status(&format!("{WORKER_EXIT_STATUS_PREFIX}not-a-number\n")),
            None
        );
        assert_eq!(
            parse_worker_exit_status(&format!(
                "worker output without a final newline{WORKER_EXIT_STATUS_PREFIX}17\n"
            )),
            Some(17)
        );
        assert_eq!(
            parse_worker_exit_status(&format!(
                "{WORKER_EXIT_STATUS_PREFIX}17\n{WORKER_EXIT_STATUS_PREFIX}not-a-number\n"
            )),
            None
        );
    }

    // ── Orchestration against a stubbed transport ────────────────────────────

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Push(String, String),
        Run(Vec<String>),
        AddForward { remote: String, local: String },
        CancelForward { remote: String, local: String },
    }

    /// What the stubbed liveness probe (`run_shell` with a `kill -0`
    /// script) reports back.
    #[derive(Clone, Copy)]
    enum LivenessStub {
        /// Echo the ALIVE sentinel — worker survived the settle.
        Alive,
        /// Echo the DEAD sentinel — worker was gone after the settle.
        Dead,
        /// Echo neither sentinel — models a probe that ran but produced
        /// unreadable output (inconclusive; the launch is kept).
        NoSentinel,
        /// The transport itself errors — models the ssh probe failing to
        /// run at all (also inconclusive).
        TransportError,
    }

    /// What the bounded `worker.log` tail command reports once liveness
    /// has proven that the supervisor is gone.
    #[derive(Clone, Copy)]
    enum WorkerLogStub {
        Content(&'static str),
        Empty,
        CommandFailure,
        TransportError,
    }

    /// Stubbed transport: records every call and returns a canned exit
    /// status for the wrapper-launch `run` (the one whose argv[0] ==
    /// "env"). Forward add succeeds unless `fail_forward` is set. The
    /// liveness probe (`run_shell`) reports `liveness`.
    struct FakeExec {
        calls: Mutex<Vec<Call>>,
        wrapper_exit: i32,
        wrapper_stderr: String,
        fail_forward: bool,
        forward_transport_error: bool,
        liveness: LivenessStub,
        worker_log: WorkerLogStub,
        /// Contents of `<workspace>/.boss/worker.pid` for pid-less reap.
        published_worker_pid: Option<i64>,
        /// Pids a `/proc/*/environ` scan would return when the pid file is
        /// missing.
        environ_scan_pids: Vec<i64>,
        /// Exit status for `rm -rf` of a staged run directory.
        cleanup_status: i32,
    }

    impl FakeExec {
        fn new(wrapper_exit: i32, wrapper_stderr: &str) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                wrapper_exit,
                wrapper_stderr: wrapper_stderr.to_owned(),
                fail_forward: false,
                forward_transport_error: false,
                // Default: a spawned worker is alive, so the happy path
                // exercises the real "alive" branch of the liveness ack.
                liveness: LivenessStub::Alive,
                worker_log: WorkerLogStub::Empty,
                published_worker_pid: None,
                environ_scan_pids: Vec::new(),
                cleanup_status: 0,
            }
        }
        fn with_forward_transport_error(mut self) -> Self {
            self.forward_transport_error = true;
            self
        }
        fn with_failing_cleanup(mut self) -> Self {
            self.cleanup_status = 1;
            self
        }
        fn with_published_worker_pid(mut self, pid: i64) -> Self {
            self.published_worker_pid = Some(pid);
            self
        }
        fn with_environ_scan_pids(mut self, pids: Vec<i64>) -> Self {
            self.environ_scan_pids = pids;
            self
        }
        fn with_liveness(mut self, liveness: LivenessStub) -> Self {
            self.liveness = liveness;
            self
        }
        fn with_worker_log(mut self, worker_log: WorkerLogStub) -> Self {
            self.worker_log = worker_log;
            self
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SshExec for FakeExec {
        async fn scp_push(&self, local: &std::path::Path, remote: &str) -> Result<SshOutput> {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(local)?.permissions().mode() & 0o777, 0o600);
            self.calls
                .lock()
                .unwrap()
                .push(Call::Push(remote.to_owned(), std::fs::read_to_string(local)?));
            Ok(SshOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn host_id(&self) -> &str {
            "fake"
        }
        async fn run(&self, argv: &[&str]) -> Result<SshOutput> {
            let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            self.calls.lock().unwrap().push(Call::Run(owned.clone()));
            // The wrapper launch is the `env …` invocation; the stale-
            // socket cleanup is `rm -f …` and always succeeds.
            if owned.first().map(String::as_str) == Some("env") {
                Ok(SshOutput {
                    status: self.wrapper_exit,
                    stdout: String::new(),
                    stderr: self.wrapper_stderr.clone(),
                })
            } else if owned.first().map(String::as_str) == Some("rm") && owned.get(1).map(String::as_str) == Some("-rf")
            {
                Ok(SshOutput {
                    status: self.cleanup_status,
                    stdout: String::new(),
                    stderr: if self.cleanup_status == 0 {
                        String::new()
                    } else {
                        "rm: busy".to_owned()
                    },
                })
            } else if owned.first().map(String::as_str) == Some("cat") {
                // This fixture publishes its PID only under the Claude run directory.
                // Other registered drivers must be probed as missing.
                if let Some(pid) = self
                    .published_worker_pid
                    .filter(|_| argv.get(2).is_some_and(|path| path.contains("/.claude/runs/")))
                {
                    Ok(SshOutput {
                        status: 0,
                        stdout: format!("{pid}\n"),
                        stderr: String::new(),
                    })
                } else {
                    Ok(SshOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "No such file or directory".to_owned(),
                    })
                }
            } else {
                Ok(SshOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }
        async fn run_shell(&self, script: &str) -> Result<SshOutput> {
            self.calls.lock().unwrap().push(Call::Run(vec![script.to_owned()]));
            // The liveness probe (`kill -0`) reports its canned verdict.
            if script.contains("kill -0") {
                return match self.liveness {
                    LivenessStub::Alive => Ok(SshOutput {
                        status: 0,
                        stdout: format!("{LIVENESS_ALIVE_SENTINEL}\n"),
                        stderr: String::new(),
                    }),
                    LivenessStub::Dead => Ok(SshOutput {
                        status: 0,
                        stdout: format!("{LIVENESS_DEAD_SENTINEL}\n"),
                        stderr: String::new(),
                    }),
                    LivenessStub::NoSentinel => Ok(SshOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }),
                    LivenessStub::TransportError => Err(anyhow!("ssh probe transport failure")),
                };
            }
            // A confirmed-dead worker gets exactly one bounded tail read
            // before its events forward is cancelled.
            if script.contains("tail -c") {
                return match self.worker_log {
                    WorkerLogStub::Content(stdout) => Ok(SshOutput {
                        status: 0,
                        stdout: stdout.to_owned(),
                        stderr: String::new(),
                    }),
                    WorkerLogStub::Empty => Ok(SshOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }),
                    WorkerLogStub::CommandFailure => Ok(SshOutput {
                        status: 255,
                        stdout: String::new(),
                        stderr: "ssh: connection to host fake: Broken pipe".to_owned(),
                    }),
                    WorkerLogStub::TransportError => Err(anyhow!("ssh log capture transport failure")),
                };
            }
            if script.contains("/proc/") && script.contains("environ") {
                let stdout = self
                    .environ_scan_pids
                    .iter()
                    .map(|pid| format!("{pid}\n"))
                    .collect::<String>();
                return Ok(SshOutput {
                    status: 0,
                    stdout,
                    stderr: String::new(),
                });
            }
            Ok(SshOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn add_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput> {
            self.calls.lock().unwrap().push(Call::AddForward {
                remote: remote_socket.to_owned(),
                local: local_socket.to_owned(),
            });
            if self.forward_transport_error {
                return Err(anyhow!("ssh forward transport failure"));
            }
            Ok(SshOutput {
                status: if self.fail_forward { 255 } else { 0 },
                stdout: String::new(),
                stderr: if self.fail_forward {
                    "mux_client_forward: forwarding request failed".to_owned()
                } else {
                    String::new()
                },
            })
        }
        async fn cancel_reverse_unix_forward(&self, remote_socket: &str, local_socket: &str) -> Result<SshOutput> {
            self.calls.lock().unwrap().push(Call::CancelForward {
                remote: remote_socket.to_owned(),
                local: local_socket.to_owned(),
            });
            Ok(SshOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn sample_plan() -> RemoteSpawnPlan {
        RemoteSpawnPlan {
            run_id: "run-1".into(),
            lease_id: "lease-1".into(),
            workspace_path: "/ws".into(),
            repo_remote_url: None,
            events_socket_path: remote_events_socket_path("run-1"),
            wrapper_path: "~/.boss-remote/bin/boss-remote-run".into(),
            driver_binary: "claude".into(),
            driver_command: "python3 -I .claude/initial-prompt.py claude --model opus".into(),
            driver_env: "unset ANTHROPIC_API_KEY; ".into(),
            structured_output_kind: Some("review-result".into()),
            pr_url_output: false,
            worker_shell_single_registration: true,
        }
    }

    #[tokio::test]
    async fn remote_agent_rules_deliver_publication_ci_and_gated_questions() {
        use crate::driver::{AgentDriver, ClaudeDriver};
        use crate::worker_setup::{WorkerSetupInput, render_claude_md};
        for kind in ["chore_implementation", "revision_implementation"] {
            for protocol in [
                crate::worker_setup::WorkerTerminalProtocol::Legacy,
                crate::worker_setup::WorkerTerminalProtocol::Normal,
            ] {
                let exec = FakeExec::new(0, "");
                let input = WorkerSetupInput::builder()
                    .run_id("run-remote-rules")
                    .lease_id("lease-remote-rules")
                    .workspace_path(std::path::PathBuf::from("/remote/work space"))
                    .events_socket_path(std::path::PathBuf::from("/tmp/remote-events.sock"))
                    .boss_event_path(std::path::PathBuf::from("/remote/bin/boss-event"))
                    .execution_kind(kind)
                    .worker_terminal_protocol(protocol)
                    .build();
                crate::host_adapter::stage_remote_agent_rules(&exec, &input, &ClaudeDriver)
                    .await
                    .unwrap();
                let calls = exec.calls();
                let destination = ClaudeDriver.agent_rules_destination(&input.workspace_path, &input.run_id);
                let expected = crate::worker_setup::with_compact_instructions(render_claude_md(
                    &input,
                    &ClaudeDriver.agent_rules_preamble(false),
                    ".claude",
                ));
                let expected = boss_execution_runner::turn_end_wording::apply(&expected);
                assert!(calls.iter().any(|call| matches!(call, Call::Push(path, body)
                    if path == &destination.to_string_lossy() && body == &expected)));
                for rule in [
                    "pr create",
                    "pr update",
                    "Do not babysit CI",
                    "CI failure classification",
                ] {
                    assert!(expected.contains(rule), "missing {rule}");
                }
                assert!(!expected.contains("When you are next prompted"));
                assert!(!expected.contains("propose wait --reason"));
                assert!(
                    expected.contains("Write questions for someone arriving cold"),
                    "written worker rules must keep question guidance for {kind} with {protocol:?}"
                );
                assert!(
                    expected.contains("propose done --outcome blocked"),
                    "written worker rules must keep the done declaration for {kind} with {protocol:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn remote_grok_restricted_rules_use_bare_boss() {
        use crate::driver::{AgentDriver, GrokDriver};
        use crate::worker_setup::{WorkerKind, WorkerSetupInput};

        // Grok's rules destination reads a process-wide env var that other
        // tests override, and it is resolved once here and once when staging.
        let homes = tempfile::tempdir().unwrap();
        let _grok = boss_engine_driver::test_support::grok_homes_override(homes.path());
        let driver = GrokDriver::default();
        for kind in [
            WorkerKind::AnswerAgent,
            WorkerKind::ReviewGuide,
            WorkerKind::Progression,
        ] {
            let exec = FakeExec::new(0, "");
            let submission = if kind == WorkerKind::AnswerAgent {
                "boss comment reply"
            } else {
                "boss propose"
            };
            let input = WorkerSetupInput::builder()
                .run_id("run-remote-restricted")
                .lease_id("lease-remote-restricted")
                .workspace_path(std::path::PathBuf::from("/remote/work space"))
                .events_socket_path(std::path::PathBuf::from("/tmp/remote-events.sock"))
                .boss_event_path(std::path::PathBuf::from("/remote/bin/boss-event"))
                .execution_kind("restricted")
                .worker_kind(kind)
                .build();
            crate::host_adapter::stage_remote_agent_rules(&exec, &input, &driver)
                .await
                .unwrap();
            let destination = driver.agent_rules_destination(&input.workspace_path, &input.run_id);
            let calls = exec.calls();
            let rules = calls
                .iter()
                .find_map(|call| match call {
                    Call::Push(path, body) if path == &destination.to_string_lossy() => Some(body),
                    _ => None,
                })
                .expect("rules must be shipped to the driver's destination");
            assert!(!rules.contains(boss_engine_worker_bin::WORKER_BOSS_INVOCATION));
            assert!(rules.contains(submission));
        }
    }

    #[tokio::test]
    async fn remote_initial_input_is_private_and_uses_an_absolute_launcher() {
        use crate::driver::AgentDriver;
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n");
        let driver = crate::driver::ClaudeDriver;
        let invocation = driver.spawn_invocation(crate::driver::SpawnRequest {
            model: "opus",
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some("run-1"),
        });
        let directory = "/remote/work space/.claude/runs/run-1";
        let sentinel = "PRIVATE_REMOTE_BRIEF_SENTINEL";
        let command = crate::host_adapter::stage_remote_initial_input(
            &exec,
            "run-1",
            directory,
            sentinel,
            &driver,
            &invocation.command,
        )
        .await
        .unwrap();
        assert!(command.starts_with("python3 -I '/remote/work space/.claude/runs/run-1'/initial-prompt.py "));
        assert!(!command.contains("python3 .claude/initial-prompt.py"));
        let mut plan = sample_plan();
        plan.driver_command = command;
        perform_remote_launch(&exec, &plan, "/tmp/engine.sock").await.unwrap();
        let calls = exec.calls();
        for name in ["initial-prompt.txt", "initial-prompt.py", "initial-prompt.json"] {
            let remote = format!("{directory}/{name}");
            assert!(
                calls
                    .iter()
                    .any(|call| matches!(call, Call::Push(path, _) if path == &remote))
            );
            assert!(calls.contains(&Call::Run(vec![
                "install".into(),
                "-m".into(),
                "600".into(),
                "/dev/null".into(),
                remote.clone()
            ])));
            assert!(calls.contains(&Call::Run(vec!["chmod".into(), "600".into(), remote])));
        }
        assert!(
            calls
                .iter()
                .any(|call| matches!(call, Call::Push(_, body) if body == sentinel))
        );
        for call in calls {
            if let Call::Run(arguments) = call {
                assert!(!arguments.iter().any(|argument| argument.contains(sentinel)));
            }
        }
    }

    fn lifecycle_stage<'a>(
        exec: &'a FakeExec,
        fail_after: bool,
    ) -> impl std::future::Future<Output = Result<String>> + 'a {
        use crate::driver::AgentDriver;
        async move {
            let driver = crate::driver::ClaudeDriver;
            let invocation = driver.spawn_invocation(crate::driver::SpawnRequest {
                model: "opus",
                effort: None,
                settings_path: None,
                non_opus_auto_mode: false,
                permission_mode_override: None,
                run_id: Some("run-1"),
            });
            let command = crate::host_adapter::stage_remote_initial_input(
                exec,
                "run-1",
                "/ws/.claude/runs/run-1",
                "brief",
                &driver,
                &invocation.command,
            )
            .await?;
            if fail_after {
                return Err(anyhow!("later transfer failed"));
            }
            Ok(command)
        }
    }

    fn removed_run_dirs(exec: &FakeExec) -> Vec<String> {
        exec.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Run(argv)
                    if argv.first().map(String::as_str) == Some("rm")
                        && argv.get(1).map(String::as_str) == Some("-rf") =>
                {
                    argv.last().cloned()
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn failure_after_staging_removes_the_run_directory_and_clears_the_marker() {
        let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let exec = FakeExec::new(0, "");
        let result = crate::remote_input_lifecycle::with_input_lifecycle(
            &exec,
            &db,
            "/ws",
            "run-1",
            "execution-1",
            lifecycle_stage(&exec, true),
            |_command: String| async { unreachable!("launch must not run after a staging failure") },
        )
        .await;
        assert!(result.is_err());
        assert!(removed_run_dirs(&exec).contains(&"/ws/.claude/runs/run-1".to_owned()));
        assert!(db.pending_remote_input_cleanups().unwrap().is_empty());
    }

    #[tokio::test]
    async fn immediate_worker_death_removes_the_run_directory() {
        let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead);
        let outcome = crate::remote_input_lifecycle::with_input_lifecycle(
            &exec,
            &db,
            "/ws",
            "run-1",
            "execution-1",
            lifecycle_stage(&exec, false),
            |command: String| {
                let mut plan = sample_plan();
                plan.driver_command = command;
                let exec = &exec;
                async move { perform_remote_launch(exec, &plan, "/tmp/engine.sock").await }
            },
        )
        .await
        .unwrap();
        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_DIED_IMMEDIATELY));
        assert!(removed_run_dirs(&exec).contains(&"/ws/.claude/runs/run-1".to_owned()));
        assert!(db.pending_remote_input_cleanups().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_removal_and_interrupted_launch_keep_a_pending_marker() {
        let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let exec = FakeExec::new(0, "").with_failing_cleanup();
        let _ = crate::remote_input_lifecycle::with_input_lifecycle(
            &exec,
            &db,
            "/ws",
            "run-1",
            "execution-1",
            lifecycle_stage(&exec, true),
            |_command: String| async { unreachable!() },
        )
        .await;
        assert_eq!(db.pending_remote_input_cleanups().unwrap().len(), 1);

        // A transport error during launch means the worker may be live: the
        // input is neither deleted nor forgotten.
        let exec = FakeExec::new(0, "");
        let result = crate::remote_input_lifecycle::with_input_lifecycle(
            &exec,
            &db,
            "/ws",
            "run-2",
            "execution-1",
            async { Ok(()) },
            |()| async { Err::<RemoteLaunchOutcome, _>(anyhow!("ssh connection dropped")) },
        )
        .await;
        assert!(result.is_err());
        assert!(removed_run_dirs(&exec).is_empty());
        let pending = db.pending_remote_input_cleanups().unwrap();
        assert!(
            pending
                .iter()
                .any(|item| item.run_id == "run-2" && item.workspace == "/ws")
        );
    }

    #[tokio::test]
    async fn uncertain_wrapper_exits_keep_input_and_marker() {
        for status in [255, -1, 83, 123] {
            let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
            let exec = FakeExec::new(status, "");
            let outcome = crate::remote_input_lifecycle::with_input_lifecycle(
                &exec,
                &db,
                "/ws",
                "run-1",
                "execution-1",
                lifecycle_stage(&exec, false),
                |command| {
                    let mut plan = sample_plan();
                    plan.driver_command = command;
                    let exec = &exec;
                    async move { perform_remote_launch(exec, &plan, "/tmp/engine.sock").await }
                },
            )
            .await
            .unwrap();
            assert!(!outcome.launched);
            assert_eq!(outcome.input_cleanup, InputCleanup::MayBeLive);
            assert!(removed_run_dirs(&exec).is_empty(), "status {status}");
            assert_eq!(db.pending_remote_input_cleanups().unwrap().len(), 1);
        }
    }

    /// Runs the input lifecycle against a started run, finishes that run as the
    /// dispatcher does, and reports whether it is marked never-reached.
    async fn lifecycle_marks_run(exec: FakeExec, fail_stage: bool, interrupt_launch: bool) -> bool {
        let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, product.id, "never reached");
        let execution_id = crate::test_support::create_old_execution(&db, &chore.id);
        let (_execution, run) = db
            .start_execution_run(&execution_id, "worker-1", "repo", "lease", "ws", "/ws")
            .unwrap();
        let _ = crate::remote_input_lifecycle::with_input_lifecycle(
            &exec,
            &db,
            "/ws",
            "input-1",
            &execution_id,
            lifecycle_stage(&exec, fail_stage),
            |command: String| {
                let mut plan = sample_plan();
                plan.driver_command = command;
                let exec = &exec;
                async move {
                    if interrupt_launch {
                        return Err(anyhow!("ssh connection dropped"));
                    }
                    perform_remote_launch(exec, &plan, "/tmp/engine.sock").await
                }
            },
        )
        .await;
        db.finish_execution_run(
            boss_protocol::FinishExecutionRunInput::builder()
                .execution_id(&execution_id)
                .run_id(&run.id)
                .execution_status(boss_protocol::ExecutionStatus::Failed)
                .run_status("failed")
                .build(),
        )
        .unwrap();
        db.run_provider_never_reached(&run.id).unwrap()
    }

    #[tokio::test]
    async fn confirmed_pre_launch_failures_mark_the_run() {
        assert!(
            lifecycle_marks_run(FakeExec::new(0, ""), true, false).await,
            "stage failure"
        );
        let mut refused_forward = FakeExec::new(0, "");
        refused_forward.fail_forward = true;
        assert!(
            lifecycle_marks_run(refused_forward, false, false).await,
            "refused forward"
        );
        let forward_error = FakeExec::new(0, "").with_forward_transport_error();
        assert!(
            lifecycle_marks_run(forward_error, false, false).await,
            "forward transport error"
        );
        for status in 78..=82 {
            assert!(
                lifecycle_marks_run(FakeExec::new(status, ""), false, false).await,
                "wrapper preflight exit {status}"
            );
        }
    }

    #[tokio::test]
    async fn possibly_launched_workers_leave_the_run_unmarked() {
        assert!(
            !lifecycle_marks_run(FakeExec::new(0, ""), false, true).await,
            "interrupted launch"
        );
        assert!(
            !lifecycle_marks_run(FakeExec::new(255, ""), false, false).await,
            "may be live"
        );
        let died = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead);
        assert!(!lifecycle_marks_run(died, false, false).await, "confirmed dead");
    }

    #[tokio::test]
    async fn input_probe_requires_the_attempt_pid_and_conclusive_liveness() {
        use crate::remote_input_lifecycle::probe_input_alive;
        let absent = FakeExec::new(0, "").with_liveness(LivenessStub::Dead);
        assert_eq!(probe_input_alive(&absent, "/ws", "attempt").await.unwrap(), None);
        for (probe, expected) in [(LivenessStub::Alive, true), (LivenessStub::Dead, false)] {
            let exec = FakeExec::new(0, "")
                .with_published_worker_pid(4242)
                .with_liveness(probe);
            assert_eq!(
                probe_input_alive(&exec, "/ws", "attempt").await.unwrap(),
                Some(expected)
            );
            assert!(exec.calls().contains(&Call::Run(vec![
                "cat".into(),
                "--".into(),
                "/ws/.claude/runs/attempt/worker.pid".into(),
            ])));
        }
        for probe in [LivenessStub::NoSentinel, LivenessStub::TransportError] {
            let exec = FakeExec::new(0, "")
                .with_published_worker_pid(4242)
                .with_liveness(probe);
            assert!(probe_input_alive(&exec, "/ws", "attempt").await.is_err());
        }
    }

    #[tokio::test]
    async fn happy_path_clears_socket_opens_forward_then_launches() {
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n");
        let engine_sock = "/Users/me/Library/Application Support/Boss/events.sock";
        let outcome = perform_remote_launch(&exec, &sample_plan(), engine_sock).await.unwrap();

        assert!(outcome.launched);
        assert_eq!(outcome.failure_reason, None);
        assert_eq!(outcome.remote_pid, Some(4242));

        let calls = exec.calls();
        // Order matters: stale-socket cleanup → forward → wrapper launch.
        assert_eq!(
            calls[0],
            Call::Run(vec!["rm".into(), "-f".into(), "/tmp/boss-events-run-1.sock".into(),])
        );
        assert_eq!(
            calls[1],
            Call::AddForward {
                remote: "/tmp/boss-events-run-1.sock".into(),
                local: engine_sock.into(),
            }
        );
        match &calls[2] {
            Call::Run(argv) => {
                assert_eq!(argv[0], "env");
                assert!(argv.contains(&"BOSS_RUN_ID=run-1".to_owned()));
                assert!(argv.contains(&"BOSS_EVENTS_SOCKET=/tmp/boss-events-run-1.sock".to_owned()));
                assert!(
                    argv.contains(&"BOSS_DRIVER=claude".to_owned()),
                    "remote launch must pass the resolved driver binary, got {argv:?}"
                );
            }
            other => panic!("expected wrapper launch run, got {other:?}"),
        }
        // No cancel on the happy path — the forward must persist for the run.
        assert!(!calls.iter().any(|c| matches!(c, Call::CancelForward { .. })));
    }

    #[tokio::test]
    async fn wrapper_sentinel_failure_maps_reason_and_cancels_forward() {
        // 79 == resolved driver binary missing.
        let exec = FakeExec::new(79, "boss-remote-run: `codex` not found on PATH\n");
        let mut plan = sample_plan();
        plan.driver_binary = "codex".into();
        let outcome = perform_remote_launch(&exec, &plan, "/engine.sock").await.unwrap();

        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_MISSING_DRIVER));
        assert!(outcome.detail.unwrap().contains("codex"));

        // The forward we opened before the failed launch is torn down.
        assert!(exec.calls().iter().any(|c| matches!(c, Call::CancelForward { .. })));
    }

    #[tokio::test]
    async fn forward_failure_short_circuits_before_launch() {
        let mut exec = FakeExec::new(0, "");
        exec.fail_forward = true;
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_LAUNCH_FAILED));
        // The wrapper launch must never run if the forward didn't come up.
        assert!(!exec.calls().iter().any(|c| matches!(
            c,
            Call::Run(argv) if argv.first().map(String::as_str) == Some("env")
        )));
    }

    #[tokio::test]
    async fn worker_dead_after_launch_reports_its_log_and_exit_status_then_cancels_forward() {
        // Wrapper exit 0 with a pid, but the worker is already gone at the
        // liveness re-probe (failure-mode B: launched then died instantly).
        // This MUST become a terminal launch failure — not a phantom
        // success — and tear down the forward so it doesn't leak.
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead)
            .with_worker_log(WorkerLogStub::Content(
                "Failed to authenticate: OAuth session expired and could not be refreshed\n\
                 boss-remote-run: worker exited with status=17\n",
            ));
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert!(
            !outcome.launched,
            "a worker that died at the ack must not count as launched"
        );
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_DIED_IMMEDIATELY));
        assert_eq!(
            outcome.remote_pid,
            Some(4242),
            "the dead pid is surfaced for diagnostics"
        );
        let detail = outcome.detail.unwrap();
        assert!(detail.contains("4242"));
        assert!(detail.contains("measured by liveness probe"));
        assert!(detail.contains("Failed to authenticate: OAuth session expired and could not be refreshed"));
        assert!(detail.contains("worker-reported exit status 17"));
        assert!(detail.contains("bytes):\nFailed to authenticate"));
        assert!(!detail.contains("claude exited immediately"));
        assert!(
            exec.calls().iter().any(|call| matches!(
                call,
                Call::Run(argv) if argv.first().is_some_and(|script| *script == format!("tail -c {WORKER_LOG_TAIL_BYTES} -- '/ws/.boss/worker.log'"))
            )),
            "the dead-worker path must issue one byte-bounded log tail",
        );
        // The forward opened before the (failed) launch is torn down.
        assert!(exec.calls().iter().any(|c| matches!(c, Call::CancelForward { .. })));
    }

    #[tokio::test]
    async fn worker_dead_after_launch_keeps_death_report_when_log_capture_fails() {
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead)
            .with_worker_log(WorkerLogStub::CommandFailure);
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_DIED_IMMEDIATELY));
        let detail = outcome.detail.unwrap();
        assert!(detail.contains("worker pid 4242 was not alive 2s after launch"));
        assert!(detail.contains("worker log capture failed"));
        assert!(detail.contains("Broken pipe"));
    }

    #[tokio::test]
    async fn worker_dead_after_launch_reports_an_empty_log_exactly() {
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead)
            .with_worker_log(WorkerLogStub::Empty);
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert_eq!(
            outcome.detail.unwrap(),
            "worker pid 4242 was not alive 2s after launch (measured by liveness probe); worker log capture was empty"
        );
    }

    #[tokio::test]
    async fn worker_dead_after_launch_keeps_death_report_when_log_transport_errors() {
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=4242\n")
            .with_liveness(LivenessStub::Dead)
            .with_worker_log(WorkerLogStub::TransportError);
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_DIED_IMMEDIATELY));
        assert!(
            outcome
                .detail
                .unwrap()
                .contains("worker log capture failed: ssh log capture transport failure")
        );
    }

    #[tokio::test]
    async fn worker_alive_after_launch_is_a_genuine_launch() {
        // The ack confirms the worker survived the settle → launched.
        let exec = FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=99\n")
            .with_liveness(LivenessStub::Alive);
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();

        assert!(outcome.launched);
        assert_eq!(outcome.failure_reason, None);
        assert_eq!(outcome.remote_pid, Some(99));
        // A live worker's forward must persist — no cancel.
        assert!(!exec.calls().iter().any(|c| matches!(c, Call::CancelForward { .. })));
        // The liveness probe actually ran.
        assert!(
            exec.calls()
                .iter()
                .any(|c| matches!(c, Call::Run(argv) if argv.first().is_some_and(|s| s.contains("kill -0")))),
            "the liveness ack must issue a kill -0 probe",
        );
    }

    #[tokio::test]
    async fn inconclusive_liveness_probe_keeps_the_launch() {
        // A probe that produces no verdict (mangled output OR a transport
        // failure) must NOT fail a spawn — that would false-negative a
        // healthy worker. The launch is kept; the reconciler re-checks.
        for stub in [LivenessStub::NoSentinel, LivenessStub::TransportError] {
            let exec =
                FakeExec::new(0, "boss-remote-run: starting run_id=run-1 version=eng-x pid=7\n").with_liveness(stub);
            let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
                .await
                .unwrap();
            assert!(outcome.launched, "an inconclusive probe must keep the launch");
            assert_eq!(outcome.failure_reason, None);
            assert_eq!(outcome.remote_pid, Some(7));
            assert!(!exec.calls().iter().any(|c| matches!(c, Call::CancelForward { .. })));
        }
    }

    #[tokio::test]
    async fn no_pid_in_handshake_skips_the_liveness_probe() {
        // Without a parsed pid there is nothing to `kill -0`; the launch
        // is kept as before (conservative — the reconciler is the backstop)
        // and no probe is issued.
        let exec = FakeExec::new(0, "boss-remote-run: starting (no pid line)\n").with_liveness(LivenessStub::Dead);
        let outcome = perform_remote_launch(&exec, &sample_plan(), "/engine.sock")
            .await
            .unwrap();
        assert!(outcome.launched);
        assert_eq!(outcome.remote_pid, None);
        assert!(
            !exec
                .calls()
                .iter()
                .any(|c| matches!(c, Call::Run(argv) if argv.first().is_some_and(|s| s.contains("kill -0")))),
            "no pid → no liveness probe",
        );
    }

    #[tokio::test]
    async fn reestablish_forward_clears_socket_then_reforwards_without_relaunch() {
        // Reattach must restore the tunnel WITHOUT relaunching the
        // detached worker: the only calls are the stale-socket cleanup
        // and the `-O forward`. A stray `env …` wrapper launch here
        // would double-spawn the worker.
        let exec = FakeExec::new(0, "");
        let remote_sock = remote_events_socket_path("exec-7");
        let engine_sock = "/Users/me/Library/Application Support/Boss/events.sock";
        let outcome = reestablish_events_forward(&exec, &remote_sock, engine_sock)
            .await
            .unwrap();

        assert!(outcome.launched);
        assert_eq!(outcome.failure_reason, None);

        let calls = exec.calls();
        assert_eq!(calls[0], Call::Run(vec!["rm".into(), "-f".into(), remote_sock.clone()]));
        assert_eq!(
            calls[1],
            Call::AddForward {
                remote: remote_sock,
                local: engine_sock.into(),
            }
        );
        // No worker relaunch on reattach.
        assert!(!calls.iter().any(|c| matches!(
            c,
            Call::Run(argv) if argv.first().map(String::as_str) == Some("env")
        )));
        // No cancel — the restored forward must persist for the run.
        assert!(!calls.iter().any(|c| matches!(c, Call::CancelForward { .. })));
    }

    #[tokio::test]
    async fn reestablish_forward_reports_failure_when_forward_rejected() {
        let mut exec = FakeExec::new(0, "");
        exec.fail_forward = true;
        let outcome = reestablish_events_forward(&exec, &remote_events_socket_path("exec-9"), "/engine.sock")
            .await
            .unwrap();
        assert!(!outcome.launched);
        assert_eq!(outcome.failure_reason, Some(REASON_WORKER_LAUNCH_FAILED));
        assert!(outcome.detail.unwrap().contains("forwarding request failed"));
    }

    #[tokio::test]
    async fn failed_remote_turn_uses_owned_cleanup_even_with_stale_pid_evidence() {
        for (exec, pid) in [
            (FakeExec::new(0, ""), Some(4242)),
            (FakeExec::new(0, "").with_published_worker_pid(7777), None),
            (FakeExec::new(0, "").with_environ_scan_pids(vec![4242, 4243]), None),
            (FakeExec::new(1, ""), None),
        ] {
            reap_failed_remote_turn(
                &exec,
                "run-1",
                pid,
                "/remote/ws",
                "/tmp/boss-events-run-1.sock",
                "/engine.sock",
            )
            .await;
            let calls = exec.calls();
            assert_eq!(
                calls.len(),
                2,
                "cleanup and forward cancellation are the only operations"
            );
            assert!(matches!(&calls[0], Call::Run(argv) if argv == &[
                "python3", "-c", boss_worker_processes::SCRIPT.as_str(), "BOSS_RUN_ID", "run-1", "/remote/ws"
            ]));
            assert!(matches!(&calls[1], Call::CancelForward { remote, local }
                if remote == "/tmp/boss-events-run-1.sock" && local == "/engine.sock"));
        }
    }

    #[test]
    fn parse_published_worker_pid_accepts_a_single_positive_pid() {
        assert_eq!(parse_published_worker_pid("7777\n"), Some(7777));
        assert_eq!(parse_published_worker_pid("  12 "), Some(12));
        assert_eq!(parse_published_worker_pid(""), None);
        assert_eq!(parse_published_worker_pid("1"), None);
        assert_eq!(parse_published_worker_pid("not-a-pid"), None);
    }
}
