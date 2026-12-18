use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(test)]
use std::thread;
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;

use crate::app::CubeError;
use crate::lock::RepoLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInvocation {
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    /// Extra environment variables to inject into the child process.
    /// Applied after cube's standard env (NO_COLOR, GIT_SSH_COMMAND, etc.).
    pub env: Vec<(String, String)>,
}

pub struct CommandOutput {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub trait CommandRunner {
    /// Export command output without stripping whitespace or decoding bytes.
    fn run_to_file(
        &self,
        invocation: &CommandInvocation,
        destination: &Path,
        timeout: Duration,
    ) -> Result<(), CubeError> {
        std::fs::write(destination, self.run_with_timeout(invocation, timeout)?).map_err(CubeError::Io)
    }
    /// Shared-store critical section for remote changes and temporary-remote fetches.
    ///
    /// jj rewrites the store's git config for each remote change under a
    /// fail-fast config lock, so two cube processes adding their temporary
    /// fetch remotes at once make one of them fail instead of waiting. Fetches
    /// also hold this lock because git shares shallow.lock across remotes.
    fn lock_git_remotes(&self, cwd: &Path) -> Result<crate::lock::RepoLock, CubeError> {
        crate::lock::RepoLock::for_git_remotes(cwd)
    }

    fn run(&self, invocation: &CommandInvocation) -> Result<String, CubeError>;

    /// Like [`CommandRunner::run`] but returns stdout untouched: no trimming
    /// and no lossy UTF-8 decoding. Use for NUL-delimited output carrying
    /// arbitrary file names. Test doubles inherit the `run` result.
    fn run_raw(&self, invocation: &CommandInvocation) -> Result<Vec<u8>, CubeError> {
        self.run(invocation).map(String::into_bytes)
    }

    /// Retain both streams and status, including unsuccessful exits.
    fn run_output_with_timeout(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
    ) -> Result<CommandOutput, CubeError> {
        match self.run_with_timeout(invocation, timeout) {
            Ok(stdout) => Ok(CommandOutput {
                status: Some(0),
                stdout,
                stderr: String::new(),
            }),
            Err(CubeError::CommandFailed { status, stderr, .. }) => Ok(CommandOutput {
                status,
                stdout: String::new(),
                stderr,
            }),
            Err(error) => Err(error),
        }
    }

    /// Cleanup runs in an isolated group and retains both output streams.
    fn run_cleanup(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String, CubeError> {
        self.run_with_timeout(invocation, timeout)
    }

    /// Run a command with an upper bound on its wall-clock time. On expiry the
    /// child process is killed and reaped, and [`CubeError::CommandTimedOut`]
    /// is returned, so cube never blocks indefinitely on a wedged subprocess
    /// (e.g. a `jj git fetch` whose ssh connection went half-open).
    ///
    /// The default implementation ignores the timeout and delegates to
    /// [`CommandRunner::run`]; test fakes complete instantly, so they need no
    /// timeout handling. [`RealCommandRunner`] overrides this to enforce the
    /// bound against a real child process.
    fn run_with_timeout(&self, invocation: &CommandInvocation, _timeout: Duration) -> Result<String, CubeError> {
        self.run(invocation)
    }

    /// Bound maintenance-gate admission separately from subprocess execution.
    /// Interactive inspections can refuse maintenance contention without waiting.
    fn run_with_gate_wait(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
        _gate_wait: Duration,
    ) -> Result<String, CubeError> {
        self.run_with_timeout(invocation, timeout)
    }

    /// The `cube` binary a runner would start to run another cube command
    /// out of process. Only [`RealCommandRunner`] knows one: it is the
    /// running executable. A test double never resolves the running
    /// executable, because under `cube_lib_test` that is the test binary and
    /// re-running it with cube arguments runs every test whose name those
    /// arguments match, each of which spawns again (this fork-bombed a dev
    /// Mac on 2026-10-23). The default therefore refuses, loudly: a runner
    /// that wants detached cube children opts in by overriding both this and
    /// [`CommandRunner::spawn_detached`].
    fn cube_executable(&self) -> Result<PathBuf, CubeError> {
        Err(CubeError::NotImplemented(
            "this command runner cannot locate a cube executable".to_owned(),
        ))
    }

    /// Start `invocation` without waiting for it: standard streams closed,
    /// never joined, free to outlive this process. Returns the child's pid.
    /// Test doubles record the request and start nothing (see
    /// [`CommandRunner::cube_executable`] for why nothing may ever spawn by
    /// default).
    fn spawn_detached(&self, invocation: &CommandInvocation) -> Result<u32, CubeError> {
        Err(CubeError::NotImplemented(format!(
            "this command runner cannot start `{}` detached",
            invocation.program
        )))
    }
}

/// How often [`RealCommandRunner::run_with_timeout`] emits a stderr progress
/// line while a subprocess is still running. Long enough not to spam a
/// normal-latency command, short enough that a caller's own output-silence
/// timeout (commonly ~120s) never fires on a command that is still making
/// progress under lock contention.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Whole seconds to report for a timeout, rounded up: a 999ms budget that ran
/// out is "within 1s", never "within 0s", which reads as a command that was
/// given no time at all.
fn reported_timeout_secs(timeout: Duration) -> u64 {
    timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0)
}

pub struct RealCommandRunner;

/// Environment marker on a `jj` invocation made by the maintenance pass
/// itself, which already holds the appropriate [`JjGate`] reservation.
pub const JJ_GATE_HELD_ENV: &str = "CUBE_JJ_GATE_HELD";

/// Bound on the working-copy refresh a reader performs while recovering a
/// quarantined store; the store is closed to every reader until it ends.
const REFRESH_RECOVERY_TIMEOUT: Duration = Duration::from_secs(120);

/// Host-wide gate between cube's own `jj` commands and shared-store
/// maintenance. Every `jj` command cube starts holds the gate shared for its
/// run; the op-log abandon holds it exclusive from before the abandon until
/// the operation heads are verified, so no cube-started jj command can load
/// the pre-rewrite head. A `jj` command started by something that does not
/// go through cube (a worker's own shell, the engine) cannot take part; the
/// maintenance pass covers those with its process-table probes and head
/// checks.
pub struct JjGate {
    _file: RepoLock,
    quarantine: PathBuf,
}

impl JjGate {
    /// Fail closed across a killed maintenance process or a partial head
    /// update. Refuses to replace a marker that is already present, so one
    /// pass can never take over another store's unverified rewrite.
    pub fn quarantine(&self, source: &Path) -> Result<(), CubeError> {
        let parent = self.quarantine.parent().expect("gate has a parent");
        let mut marker = tempfile::NamedTempFile::new_in(parent).map_err(CubeError::Io)?;
        marker
            .write_all(source.display().to_string().as_bytes())
            .map_err(CubeError::Io)?;
        marker.as_file().sync_all().map_err(CubeError::Io)?;
        // Publish a complete owner without replacing another pass's marker.
        fs::hard_link(marker.path(), &self.quarantine).map_err(CubeError::Io)?;
        File::open(parent).and_then(|dir| dir.sync_all()).map_err(CubeError::Io)
    }

    /// Lift the marker, but only when it names `source`, the store whose
    /// heads were just verified. Another store's marker stays.
    pub fn clear_quarantine(&self, source: &Path) -> Result<(), CubeError> {
        match self.quarantine_owner()? {
            Some(owner) if owner == source.display().to_string() => {
                fs::remove_file(&self.quarantine).map_err(CubeError::Io)
            }
            Some(owner) => Err(CubeError::InvalidArgument(format!(
                "jj maintenance marker {} names {owner}, not {}; leaving it in place",
                self.quarantine.display(),
                source.display()
            ))),
            None => Ok(()),
        }
    }

    /// Where the pending-refresh record for this gate lives.
    fn refresh_path(&self) -> PathBuf {
        self.quarantine.with_extension("refresh")
    }

    /// Record, durably and before the new head is published, that the store's
    /// primary working copy must be refreshed onto `rewritten`, which replaces
    /// the head `original`. While the record exists the quarantine cannot be
    /// lifted: a rewrite whose refresh did not finish leaves the working copy
    /// on an operation that no longer exists, and workspace creation fails
    /// until it is refreshed. Both operations are recorded because the record
    /// is written before publication: recovery must tell a rewrite that was
    /// published from one that never was.
    pub fn require_refresh(&self, original: &str, rewritten: &str) -> Result<(), CubeError> {
        let parent = self.quarantine.parent().expect("gate has a parent");
        let mut record = tempfile::NamedTempFile::new_in(parent).map_err(CubeError::Io)?;
        record
            .write_all(format!("{original}\n{rewritten}").as_bytes())
            .map_err(CubeError::Io)?;
        record.as_file().sync_all().map_err(CubeError::Io)?;
        record
            .persist(self.refresh_path())
            .map_err(|e| CubeError::Io(e.error))?;
        File::open(parent).and_then(|dir| dir.sync_all()).map_err(CubeError::Io)
    }

    /// The `(original, rewritten)` operations of a rewrite whose refresh is
    /// still owed, if any.
    pub fn pending_refresh(&self) -> Result<Option<(String, String)>, CubeError> {
        match fs::read_to_string(self.refresh_path()) {
            Ok(record) => match record.split_once('\n') {
                Some((original, rewritten)) if !original.is_empty() && !rewritten.is_empty() => {
                    Ok(Some((original.to_owned(), rewritten.to_owned())))
                }
                _ => Err(CubeError::MaintenanceQuarantined(
                    "unknown owner (malformed refresh record)".into(),
                )),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(CubeError::MaintenanceQuarantined(
                "unknown owner (unreadable refresh record)".into(),
            )),
        }
    }

    /// Drop the refresh record once the refresh was verified.
    pub fn clear_refresh(&self) -> Result<(), CubeError> {
        match fs::remove_file(self.refresh_path()) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(CubeError::Io(err)),
            _ => Ok(()),
        }
    }

    /// The store the current marker names, if any.
    pub fn quarantine_owner(&self) -> Result<Option<String>, CubeError> {
        match fs::read_to_string(&self.quarantine) {
            Ok(owner) => Ok(Some(owner)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(CubeError::MaintenanceQuarantined(
                "unknown owner (unreadable marker)".into(),
            )),
        }
    }

    /// Where the marker for the gate at `lock_path` lives.
    pub fn quarantine_path(lock_path: &Path) -> PathBuf {
        lock_path.with_extension("blocked")
    }

    /// Take a reader reservation before claiming a workspace or waiting on
    /// the lease registry lock. Maintenance contention must not leave a
    /// partially prepared lease or a convoy behind the registry lock.
    pub fn shared_for_database(database_path: Option<&Path>) -> Result<Self, CubeError> {
        Self::shared_for_database_with_runner(database_path, &RealCommandRunner)
    }

    pub(crate) fn shared_for_database_with_runner(
        database_path: Option<&Path>,
        runner: &dyn CommandRunner,
    ) -> Result<Self, CubeError> {
        let data_dir = match database_path.and_then(Path::parent) {
            Some(parent) => parent.to_path_buf(),
            None => crate::paths::data_dir()?,
        };
        Self::shared_with_runner(&Self::path(&data_dir), JJ_GATE_WAIT, runner)
    }

    pub fn path(data_dir: &Path) -> std::path::PathBuf {
        data_dir.join("locks").join("jj-maintenance.lock")
    }

    pub fn shared(lock_path: &Path, wait: Duration) -> Result<Self, CubeError> {
        Self::shared_with_runner(lock_path, wait, &RealCommandRunner)
    }

    pub(crate) fn shared_with_runner(
        lock_path: &Path,
        wait: Duration,
        runner: &dyn CommandRunner,
    ) -> Result<Self, CubeError> {
        match Self::acquire_within(lock_path, wait, false) {
            Err(CubeError::MaintenanceQuarantined(owner)) => {
                // The shared handle has dropped. Never upgrade a shared flock:
                // another reader may be attempting recovery at the same time.
                let gate =
                    Self::exclusive(lock_path, Duration::ZERO).map_err(|_| CubeError::MaintenanceQuarantined(owner))?;
                gate.recover_quarantine(runner)?;
                drop(gate);
                Self::acquire_within(lock_path, wait, false)
            }
            result => result,
        }
    }

    /// Under exclusivity, wait for any orphaned abandon child before trusting
    /// even a single old head. No registration is needed for owner recovery.
    pub(crate) fn recover_quarantine(&self, runner: &dyn CommandRunner) -> Result<(), CubeError> {
        let Some(owner) = self.quarantine_owner()? else {
            return Ok(());
        };
        let source = Path::new(&owner);
        if owner.trim().is_empty() || !source.is_absolute() {
            return Err(CubeError::MaintenanceQuarantined(
                "unknown owner (invalid marker)".into(),
            ));
        }
        if !crate::app::store_gc::wait_for_jj_quiescence(runner, source, Duration::ZERO, Duration::ZERO)
            .map_err(|_| CubeError::MaintenanceQuarantined(owner.clone()))?
        {
            return Err(CubeError::MaintenanceQuarantined(owner));
        }
        let heads = crate::app::store_gc::count_op_heads(source)
            .map_err(|_| CubeError::MaintenanceQuarantined(owner.clone()))?;
        if heads == 0 {
            return Err(CubeError::MaintenanceQuarantined(owner));
        }
        if heads > 1 {
            return Err(CubeError::InvalidArgument(format!(
                "store {owner} holds {heads} operation heads; repair the store before running `cube repo gc <repo>`"
            )));
        }
        // A rewrite published but not yet refreshed (a failed or interrupted
        // `workspace update-stale`) is finished here, and verified, before
        // readers are admitted again.
        // The record is written before publication, so the rewrite may never
        // have been published; the store's one head says which.
        if let Some((original, rewritten)) = self.pending_refresh()? {
            crate::app::store_gc::recover_refresh(runner, source, &original, &rewritten, REFRESH_RECOVERY_TIMEOUT)
                .map_err(|error| {
                    eprintln!("cube: store gc: refreshing the working copy of {owner} failed: {error}");
                    CubeError::MaintenanceQuarantined(owner.clone())
                })?;
            self.clear_refresh()?;
        }
        self.clear_quarantine(source)
    }

    pub fn exclusive(lock_path: &Path, wait: Duration) -> Result<Self, CubeError> {
        Self::acquire_within(lock_path, wait, true)
    }

    fn acquire_within(lock_path: &Path, wait: Duration, exclusive: bool) -> Result<Self, CubeError> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|source| CubeError::LockIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let io_error = |source| CubeError::LockIo {
            path: lock_path.to_path_buf(),
            source,
        };
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(io_error)?;
        let started = Instant::now();
        loop {
            let got = if exclusive {
                FileExt::try_lock_exclusive(&file)
            } else {
                FileExt::try_lock_shared(&file)
            }
            .map_err(io_error)?;
            if got {
                let file = RepoLock::from_locked_file(file);
                let quarantine = Self::quarantine_path(lock_path);
                if !exclusive && quarantine.try_exists().map_err(CubeError::Io)? {
                    return Err(CubeError::MaintenanceQuarantined(
                        fs::read_to_string(&quarantine).unwrap_or_else(|_| "unknown owner (unreadable marker)".into()),
                    ));
                }
                return Ok(Self {
                    _file: file,
                    quarantine,
                });
            }
            if started.elapsed() >= wait {
                if wait.is_zero() {
                    return Err(CubeError::InvalidArgument(format!(
                        "jj maintenance gate busy at {}; shared-store maintenance is active; workspace status cannot run",
                        lock_path.display(),
                    )));
                }
                if !exclusive {
                    return Err(CubeError::MaintenanceBusy);
                }
                return Err(CubeError::InvalidArgument(format!(
                    "timed out after {}s waiting for the jj maintenance gate {} ({})",
                    wait.as_secs(),
                    lock_path.display(),
                    if exclusive {
                        "jj commands are still running"
                    } else {
                        "shared-store maintenance is rewriting the operation log"
                    }
                )));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// How long a cube-started `jj` command waits for the maintenance gate
/// (see [`JjGate`]) before failing loudly.
pub(crate) const JJ_GATE_WAIT: Duration = Duration::from_secs(2);

/// Hold the maintenance gate shared for the run of a `jj` command. Anything
/// else, and the maintenance pass's own `jj` commands, run ungated. A gate
/// that cannot be opened fails closed rather than racing a rewrite.
fn jj_gate(invocation: &CommandInvocation, wait: Duration) -> Result<Option<JjGate>, CubeError> {
    let is_jj = Path::new(&invocation.program)
        .file_name()
        .is_some_and(|name| name == "jj");
    if !is_jj || invocation.env.iter().any(|(k, _)| k == JJ_GATE_HELD_ENV) {
        return Ok(None);
    }
    let data_dir = match invocation.env.iter().rev().find(|(key, _)| key == "CUBE_DATA_DIR") {
        Some((_, value)) => PathBuf::from(value),
        None => crate::paths::data_dir()?,
    };
    JjGate::shared(&JjGate::path(&data_dir), wait).map(Some)
}

impl RealCommandRunner {
    pub fn invocation(cwd: &Path, program: &str, args: &[&str]) -> CommandInvocation {
        CommandInvocation {
            cwd: cwd.to_path_buf(),
            program: program.to_string(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            env: vec![],
        }
    }

    /// Apply the environment cube wants on every subprocess it spawns.
    fn configure_env(cmd: &mut Command) {
        if Path::new(cmd.get_program())
            .file_name()
            .is_some_and(|name| name == "jj")
        {
            // Concurrent leases and collection share Git's packed-ref lock.
            // Its one-second default fails under load: real `jj new` calls
            // measured 3.29s at p99 and 8.35s maximum across 50 stress runs.
            // Ten seconds covers that observed maximum with 1.65s margin;
            // the subprocess deadline still bounds the whole operation.
            // Both Git and jj's gix backend read the indexed variables; gix
            // does not read the older GIT_CONFIG_PARAMETERS representation.
            // Preserve existing entries and an explicit lock-wait override.
            // Leave malformed counts intact for Git/gix to diagnose.
            let count = std::env::var_os("GIT_CONFIG_COUNT").map_or(Some(0), |value| {
                value.to_str().and_then(|value| value.parse::<usize>().ok())
            });
            if let Some(count) = count
                && let Some(next) = count.checked_add(1)
                && !(0..count).any(|index| {
                    std::env::var(format!("GIT_CONFIG_KEY_{index}"))
                        .is_ok_and(|key| key.eq_ignore_ascii_case("core.packedRefsTimeout"))
                })
            {
                cmd.env("GIT_CONFIG_COUNT", next.to_string());
                cmd.env(format!("GIT_CONFIG_KEY_{count}"), "core.packedRefsTimeout");
                cmd.env(format!("GIT_CONFIG_VALUE_{count}"), "10000");
            }
        }
        // When cube's own stdout is not a terminal (e.g. piped by worker
        // automation), tell subprocesses to suppress ANSI colour codes and
        // interactive chrome. NO_COLOR is the cross-ecosystem standard; both
        // jj and gh honour it.
        if !std::io::stdout().is_terminal() {
            cmd.env("NO_COLOR", "1");
        }

        // Make a dead ssh connection fail in seconds instead of hanging on a
        // half-open TCP socket — the failure mode that wedged the per-repo
        // lock for 16+ minutes. `git` honours GIT_SSH_COMMAND directly; for
        // jj's own transport this is best-effort, with the run_with_timeout
        // bound as the hard backstop. Respect an operator-supplied override.
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            cmd.env(
                "GIT_SSH_COMMAND",
                "ssh -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3",
            );
        }

        // Suppress git credential prompts unconditionally. cube runs headless
        // and has no terminal to type into; a credential prompt would hang the
        // subprocess until run_with_timeout kills it. Setting this to "0"
        // makes git fail immediately with an auth error instead of hanging.
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
}

impl CommandRunner for RealCommandRunner {
    fn run_to_file(
        &self,
        invocation: &CommandInvocation,
        destination: &Path,
        timeout: Duration,
    ) -> Result<(), CubeError> {
        let output = self
            .run_with_timeout_capturing_output(invocation, &[], timeout)?
            .ok_or_else(|| CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: reported_timeout_secs(timeout),
            })?;
        if !output.status.success() {
            return Err(CubeError::CommandFailed {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        std::fs::write(destination, output.stdout).map_err(CubeError::Io)
    }
    fn run(&self, invocation: &CommandInvocation) -> Result<String, CubeError> {
        self.run_raw(invocation)
            .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
    }

    fn run_raw(&self, invocation: &CommandInvocation) -> Result<Vec<u8>, CubeError> {
        // `run` has no deadline of its own; the preparation gets a generous one.
        self.prepare(invocation, Duration::from_secs(300))?;
        let _gate = jj_gate(invocation, JJ_GATE_WAIT)?;
        let mut cmd = Command::new(&invocation.program);
        cmd.args(compatible_args(invocation)?).current_dir(&invocation.cwd);
        Self::configure_env(&mut cmd);
        for (k, v) in &invocation.env {
            cmd.env(k, v);
        }
        let output = cmd.output().map_err(CubeError::Io)?;
        if let Some(failure) = unmatched_name_failure(invocation, &output)? {
            return Err(failure);
        }
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(CubeError::CommandFailed {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            })
        }
    }

    fn run_output_with_timeout(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
    ) -> Result<CommandOutput, CubeError> {
        let output = self
            .run_with_timeout_capturing_output(invocation, &[], timeout)?
            .ok_or_else(|| CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: reported_timeout_secs(timeout),
            })?;
        Ok(CommandOutput {
            status: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn run_cleanup(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String, CubeError> {
        let _gate = jj_gate(invocation, JJ_GATE_WAIT)?;
        let output = self
            .run_with_timeout_capturing_output_and_heartbeat(
                invocation,
                &[],
                timeout,
                HEARTBEAT_INTERVAL,
                true,
                |elapsed, _| eprintln!("cube: cleanup still running ({}s elapsed)", elapsed.as_secs()),
            )?
            .ok_or_else(|| CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: reported_timeout_secs(timeout),
            })?;
        let combined = [
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        if output.status.success() {
            Ok(combined)
        } else {
            Err(CubeError::CommandFailed {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                status: output.status.code(),
                stderr: combined,
            })
        }
    }

    fn run_with_timeout(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<String, CubeError> {
        self.run_with_gate_wait(invocation, timeout, JJ_GATE_WAIT)
    }

    fn run_with_gate_wait(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
        gate_wait: Duration,
    ) -> Result<String, CubeError> {
        let _phase = (gate_wait.is_zero())
            .then(|| crate::app::workspace_status::StatusPhase::start("maintenance_gate", &invocation.cwd));
        let _gate = jj_gate(invocation, gate_wait.min(timeout))?;
        drop(_phase);
        // The gate wait has its own bound (`gate_wait`) and is not charged to the
        // command: a caller that allows one second for `ps` must get a `ps` that
        // runs for up to one second, not a timeout reported before it started.
        // Only a caller that passed no budget at all is refused here.
        if timeout.is_zero() {
            return Err(CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: 0,
            });
        }
        let _phase = (gate_wait.is_zero())
            .then(|| crate::app::workspace_status::StatusPhase::start("jj_process", &invocation.cwd));
        let program = invocation.program.clone();
        let args = invocation.args.join(" ");
        self.run_with_timeout_and_heartbeat(invocation, timeout, HEARTBEAT_INTERVAL, |elapsed, timeout| {
            eprintln!(
                "cube: still waiting on `{program} {args}` ({}s elapsed, {}s deadline)...",
                elapsed.as_secs(),
                timeout.as_secs(),
            );
        })
    }

    fn cube_executable(&self) -> Result<PathBuf, CubeError> {
        std::env::current_exe().map_err(CubeError::Io)
    }

    /// The child keeps this process's process group: whatever supervises
    /// the caller (a terminal, the engine, a test harness) can still reach
    /// it with a group signal, and a child killed that way is simply run
    /// again at the next interval. It is never waited for, so it outlives a
    /// short-lived `cube workspace lease` the way a maintenance pass has to.
    fn spawn_detached(&self, invocation: &CommandInvocation) -> Result<u32, CubeError> {
        let mut cmd = Command::new(&invocation.program);
        cmd.args(compatible_args(invocation)?)
            .current_dir(&invocation.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self::configure_env(&mut cmd);
        for (k, v) in &invocation.env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().map_err(CubeError::Io)?;
        let pid = child.id();
        drop(child);
        Ok(pid)
    }
}

impl RealCommandRunner {
    /// Run the command `git_utils::jj_compat::preparatory_arguments` names for
    /// `invocation` on its jj, if there is one, with the caller's `timeout`
    /// and environment. A failure stops the command it prepares for.
    fn prepare(&self, invocation: &CommandInvocation, timeout: Duration) -> Result<(), CubeError> {
        let Some(version) = jj_version(invocation)? else {
            return Ok(());
        };
        let Some(args) = git_utils::jj_compat::preparatory_arguments(version, &invocation.args) else {
            return Ok(());
        };
        let mut preparation = invocation.clone();
        preparation.args = args;
        self.run_with_timeout(&preparation, timeout).map(drop)
    }

    /// Run a command with a wall-clock timeout, returning the raw
    /// [`std::process::Output`] regardless of exit status (`Ok(Some(_))`),
    /// or `Ok(None)` if the timeout elapsed (the child is killed and reaped
    /// first). `Err` reports an I/O failure while spawning, waiting, or
    /// reading the command's output.
    ///
    /// Unlike [`CommandRunner::run_with_timeout`], failure is not inferred
    /// from a non-zero exit code and stdout is never discarded, so callers
    /// that need the raw output on a failing exit (e.g. the checkleft push
    /// gate, which echoes checkleft's own findings) use this instead of the
    /// `Result<String, CubeError>`-returning trait method.
    ///
    /// `env_remove` lists variable names to explicitly clear from the
    /// child's environment -- e.g. to override an ambient value with an
    /// *absence* rather than a fresh value, which [`CommandInvocation::env`]
    /// cannot express since it can only add.
    pub fn run_with_timeout_capturing_output(
        &self,
        invocation: &CommandInvocation,
        env_remove: &[&str],
        timeout: Duration,
    ) -> Result<Option<std::process::Output>, CubeError> {
        let _gate = jj_gate(invocation, JJ_GATE_WAIT)?;
        let program = invocation.program.clone();
        let args = invocation.args.join(" ");
        self.run_with_timeout_capturing_output_and_heartbeat(
            invocation,
            env_remove,
            timeout,
            HEARTBEAT_INTERVAL,
            false,
            move |elapsed, timeout| {
                eprintln!(
                    "cube: still waiting on `{program} {args}` ({}s elapsed, {}s deadline)...",
                    elapsed.as_secs(),
                    timeout.as_secs(),
                );
            },
        )
    }

    /// Core of [`RealCommandRunner::run_with_timeout_capturing_output`],
    /// with the heartbeat cadence and callback injectable so tests can
    /// verify heartbeats fire without waiting out a real 15s interval or
    /// scraping process stderr.
    fn run_with_timeout_capturing_output_and_heartbeat(
        &self,
        invocation: &CommandInvocation,
        env_remove: &[&str],
        timeout: Duration,
        heartbeat_interval: Duration,
        own_process_group: bool,
        mut on_heartbeat: impl FnMut(Duration, Duration),
    ) -> Result<Option<std::process::Output>, CubeError> {
        self.prepare(invocation, timeout)?;
        let mut cmd = Command::new(&invocation.program);
        cmd.args(compatible_args(invocation)?)
            .current_dir(&invocation.cwd)
            .stdin(Stdio::null());
        Self::configure_env(&mut cmd);
        for (k, v) in &invocation.env {
            cmd.env(k, v);
        }
        for k in env_remove {
            cmd.env_remove(k);
        }

        let mut last_heartbeat = Duration::ZERO;
        match process_runner::output_bounded(
            &mut cmd,
            timeout,
            own_process_group,
            |_| {},
            |elapsed| {
                if elapsed.saturating_sub(last_heartbeat) >= heartbeat_interval {
                    on_heartbeat(elapsed, timeout);
                    last_heartbeat = elapsed;
                }
            },
        ) {
            Ok(output) => Ok(Some(output)),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(CubeError::Io(error)),
        }
    }

    /// Core of [`CommandRunner::run_with_timeout`], with the heartbeat
    /// cadence and callback injectable so tests can verify heartbeats fire
    /// without waiting out a real 15s interval or scraping process stderr.
    fn run_with_timeout_and_heartbeat(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
        heartbeat_interval: Duration,
        on_heartbeat: impl FnMut(Duration, Duration),
    ) -> Result<String, CubeError> {
        match self.run_with_timeout_capturing_output_and_heartbeat(
            invocation,
            &[],
            timeout,
            heartbeat_interval,
            false,
            on_heartbeat,
        )? {
            None => Err(CubeError::CommandTimedOut {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                timeout_secs: reported_timeout_secs(timeout),
            }),
            Some(output) => {
                if let Some(failure) = unmatched_name_failure(invocation, &output)? {
                    return Err(failure);
                }
                if output.status.success() {
                    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
                } else {
                    Err(CubeError::CommandFailed {
                        program: invocation.program.clone(),
                        args: invocation.args.clone(),
                        status: output.status.code(),
                        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                    })
                }
            }
        }
    }
}

/// The supported version of the jj `invocation` runs, or `None` for another
/// program. An unsupported jj fails here, before the command is spawned.
fn jj_version(invocation: &CommandInvocation) -> Result<Option<git_utils::jj_compat::Version>, CubeError> {
    if Path::new(&invocation.program).file_name() != Some(std::ffi::OsStr::new("jj")) {
        return Ok(None);
    }
    git_utils::jj_compat::detected_version(std::ffi::OsStr::new(&invocation.program))
        .map(Some)
        .map_err(CubeError::InvalidArgument)
}

/// Respell arguments written for jj 0.26 for the jj `invocation` runs. This
/// only rewrites arguments; any command the respelling needs first (tracking
/// the destination of a push that used `--allow-new`) is
/// [`RealCommandRunner::prepare`].
fn compatible_args(invocation: &CommandInvocation) -> Result<Vec<String>, CubeError> {
    Ok(match jj_version(invocation)? {
        Some(version) => git_utils::jj_compat::arguments(version, &invocation.args),
        None => invocation.args.clone(),
    })
}

/// The failure a zero-exit jj command stands for, when newer jj only warned
/// about a name that matched nothing.
fn unmatched_name_failure(
    invocation: &CommandInvocation,
    output: &std::process::Output,
) -> Result<Option<CubeError>, CubeError> {
    if !output.status.success() {
        return Ok(None);
    }
    let Some(version) = jj_version(invocation)? else {
        return Ok(None);
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(
        git_utils::jj_compat::unmatched_name_error(version, &invocation.args, &stderr).map(|stderr| {
            CubeError::CommandFailed {
                program: invocation.program.clone(),
                args: invocation.args.clone(),
                status: output.status.code(),
                stderr,
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jj_gate_releases_even_with_a_duplicated_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = JjGate::path(dir.path());
        let held = JjGate::shared(&path, Duration::ZERO).unwrap();
        let file = held._file.into_file();
        let inherited = file.try_clone().unwrap();
        let held = JjGate {
            _file: RepoLock::from_locked_file(file),
            quarantine: held.quarantine,
        };
        drop(held);
        let exclusive = JjGate::exclusive(&path, Duration::ZERO).unwrap();
        drop(exclusive);
        drop(inherited);
    }

    #[test]
    fn run_with_timeout_returns_output_for_fast_command() {
        let runner = RealCommandRunner;
        let dir = std::env::temp_dir();
        let out = runner
            .run_with_timeout(
                &RealCommandRunner::invocation(&dir, "echo", &["hello"]),
                Duration::from_secs(10),
            )
            .expect("fast command should succeed");
        assert_eq!(out, "hello");
    }

    #[test]
    fn spawn_detached_starts_the_program_and_returns_without_waiting() {
        let runner = RealCommandRunner;
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let script = format!("sleep 0.2; touch '{}'", marker.display());
        let started = Instant::now();
        let pid = runner
            .spawn_detached(&RealCommandRunner::invocation(dir.path(), "sh", &["-c", &script]))
            .expect("spawn");
        assert!(pid > 0);
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "spawn_detached must not wait"
        );
        assert!(!marker.exists(), "the child had not run yet");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(marker.exists(), "the detached child never ran");
    }

    #[test]
    fn cube_executable_is_the_running_binary() {
        let exe = RealCommandRunner.cube_executable().expect("current exe");
        assert_eq!(exe, std::env::current_exe().unwrap());
    }

    #[test]
    fn run_with_timeout_kills_descendants_of_the_command() {
        let runner = RealCommandRunner;
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("survived");
        // The shell backgrounds a grandchild that would write the marker after
        // the deadline; killing only the direct child would let it.
        let script = format!("(sleep 1; touch '{}') & wait", marker.display());
        let err = runner
            .run_cleanup(
                &RealCommandRunner::invocation(dir.path(), "sh", &["-c", &script]),
                Duration::from_millis(200),
            )
            .expect_err("should time out");
        assert!(matches!(err, CubeError::CommandTimedOut { .. }), "got {err:?}");
        thread::sleep(Duration::from_millis(1800));
        assert!(!marker.exists(), "a descendant outlived the timeout");
    }

    #[test]
    fn cleanup_drain_is_bounded_when_a_descendant_holds_the_pipe() {
        let started = Instant::now();
        let err = RealCommandRunner
            .run_cleanup(
                &RealCommandRunner::invocation(&std::env::temp_dir(), "sh", &["-c", "sleep 60 & exit 0"]),
                Duration::from_millis(200),
            )
            .unwrap_err();
        assert!(matches!(err, CubeError::CommandTimedOut { .. }));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_cleanup_commands_lead_their_own_process_group() {
        // Use the shell builtin: process enumeration is denied by the test sandbox.
        let invocation = RealCommandRunner::invocation(
            &std::env::temp_dir(),
            "sh",
            &[
                "-c",
                "if kill -0 -$$ 2>/dev/null; then echo isolated; else echo inherited; fi",
            ],
        );
        assert_eq!(
            RealCommandRunner
                .run_with_timeout(&invocation, Duration::from_secs(5))
                .unwrap(),
            "inherited"
        );
        assert_eq!(
            RealCommandRunner
                .run_cleanup(&invocation, Duration::from_secs(5))
                .unwrap(),
            "isolated"
        );
    }

    #[test]
    fn run_with_timeout_kills_and_errors_on_slow_command() {
        let runner = RealCommandRunner;
        let dir = std::env::temp_dir();
        let started = Instant::now();
        let err = runner
            .run_with_timeout(
                &RealCommandRunner::invocation(&dir, "sleep", &["30"]),
                Duration::from_millis(200),
            )
            .expect_err("slow command should time out");
        let elapsed = started.elapsed();
        assert!(
            matches!(err, CubeError::CommandTimedOut { .. }),
            "expected CommandTimedOut, got {err:?}"
        );
        // Must return shortly after the deadline, not after the full sleep.
        assert!(
            elapsed < Duration::from_secs(5),
            "run_with_timeout returned in {elapsed:?}, expected to bail out near the 200ms deadline"
        );
    }

    #[test]
    fn a_sub_second_timeout_is_not_reported_as_zero_seconds() {
        let err = RealCommandRunner
            .run_with_timeout(
                &RealCommandRunner::invocation(&std::env::temp_dir(), "sleep", &["30"]),
                Duration::from_millis(200),
            )
            .expect_err("slow command should time out");
        assert!(
            matches!(err, CubeError::CommandTimedOut { timeout_secs: 1, .. }),
            "a 200ms budget must read as within 1s, got {err:?}"
        );
    }

    #[test]
    fn time_spent_waiting_for_the_gate_is_not_taken_from_the_command() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let jj = temp.path().join("jj");
        fs::write(
            &jj,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'jj 0.26.0'; exit 0; fi\nsleep 1\necho ran\n",
        )
        .expect("write fake jj");
        fs::set_permissions(&jj, fs::Permissions::from_mode(0o755)).expect("chmod fake jj");
        let maintenance = JjGate::exclusive(&JjGate::path(&data_dir), Duration::ZERO).expect("exclusive gate");
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(2800));
            drop(maintenance);
        });
        let mut invocation = RealCommandRunner::invocation(temp.path(), &jj.to_string_lossy(), &[]);
        invocation
            .env
            .push(("CUBE_DATA_DIR".to_string(), data_dir.to_string_lossy().into_owned()));
        // The gate opens 2.8s into a 3s budget. The command then needs 1s: it
        // only completes when the wait was not subtracted from its budget.
        let out = RealCommandRunner.run_with_gate_wait(&invocation, Duration::from_secs(3), Duration::from_secs(10));
        holder.join().expect("gate holder");
        assert_eq!(out.expect("command runs with its full budget").trim(), "ran");
    }

    #[test]
    fn run_with_timeout_emits_heartbeats_while_child_is_still_running() {
        let runner = RealCommandRunner;
        let dir = std::env::temp_dir();
        let heartbeats = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let heartbeats_cb = heartbeats.clone();
        let out = runner
            .run_with_timeout_and_heartbeat(
                &RealCommandRunner::invocation(&dir, "sleep", &["1"]),
                Duration::from_secs(10),
                Duration::from_millis(100),
                move |elapsed, timeout| {
                    heartbeats_cb.lock().unwrap().push((elapsed, timeout));
                },
            )
            .expect("command should complete within the timeout");
        assert_eq!(out, "");
        let recorded = heartbeats.lock().unwrap();
        assert!(
            !recorded.is_empty(),
            "expected at least one heartbeat while `sleep 1` was still running"
        );
        assert!(recorded.iter().all(|(_, timeout)| *timeout == Duration::from_secs(10)));
    }

    #[test]
    fn run_with_timeout_propagates_nonzero_exit() {
        let runner = RealCommandRunner;
        let dir = std::env::temp_dir();
        let err = runner
            .run_with_timeout(
                &RealCommandRunner::invocation(&dir, "false", &[]),
                Duration::from_secs(10),
            )
            .expect_err("`false` exits non-zero");
        assert!(
            matches!(err, CubeError::CommandFailed { .. }),
            "expected CommandFailed, got {err:?}"
        );
    }

    #[test]
    fn jj_gate_shared_holders_coexist_and_exclude_the_exclusive_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = JjGate::path(dir.path());
        let wait = Duration::from_millis(100);
        let first = JjGate::shared(&path, wait).unwrap();
        let _second = JjGate::shared(&path, wait).unwrap();
        assert!(JjGate::exclusive(&path, wait).is_err());
        drop(first);
        assert!(JjGate::exclusive(&path, wait).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn unsupported_jj_fails_before_running_the_requested_command() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("jj");
        std::fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'jj 0.47.0'; else touch mutated; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let invocation = RealCommandRunner::invocation(dir.path(), binary.to_str().unwrap(), &["new"]);
        for result in [
            RealCommandRunner.run(&invocation),
            RealCommandRunner.run_with_timeout(&invocation, Duration::from_secs(5)),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("0.26.x through 0.46.x"), "{error}");
            assert!(!dir.path().join("mutated").exists());
        }
    }

    #[test]
    #[cfg(unix)]
    fn newer_jj_gets_respelled_arguments_and_unmatched_names_still_fail() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("jj");
        std::fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'jj 0.46.0'; exit 0; fi\necho \"$*\" >> calls\n\
             if [ \"$3\" = master@origin ]; then echo \"Warning: No matching remote bookmarks for names: $3\" >&2; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let jj = |args: &[&str]| RealCommandRunner::invocation(dir.path(), binary.to_str().unwrap(), args);

        RealCommandRunner
            .run_with_timeout(
                &jj(&["git", "push", "-b", "feature", "--remote", "origin", "--allow-new"]),
                Duration::from_secs(5),
            )
            .unwrap();
        for result in [
            RealCommandRunner.run(&jj(&["bookmark", "track", "master@origin"])),
            RealCommandRunner.run_with_timeout(&jj(&["bookmark", "track", "master@origin"]), Duration::from_secs(5)),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, CubeError::CommandFailed { .. }), "{error:?}");
            assert!(
                error.to_string().contains("No such remote bookmark: master@origin"),
                "{error}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            "bookmark track feature@origin --ignore-working-copy\ngit push -b feature --remote origin\nbookmark track master@origin\nbookmark track master@origin\n"
        );
        let error = RealCommandRunner
            .run(&jj(&[
                "git",
                "push",
                "-b",
                "master",
                "--remote",
                "origin",
                "--allow-new",
            ]))
            .unwrap_err();
        assert!(error.to_string().contains("No such remote bookmark"), "{error}");
        assert!(
            !std::fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .contains("git push -b master")
        );
    }

    #[test]
    fn jj_gate_exclusive_holder_blocks_shared_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = JjGate::path(dir.path());
        let wait = Duration::from_millis(100);
        let held = JjGate::exclusive(&path, wait).unwrap();
        let err = JjGate::shared(&path, wait).err().expect("blocked");
        assert!(err.to_string().contains("maintenance"), "{err}");
        drop(held);
        JjGate::shared(&path, wait).unwrap();
    }
}
