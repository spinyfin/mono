use std::time::Duration;

use crate::http_download::{DownloadRequest, download_with_retry};

/// SSH options that bound connect time and detect a stalled connection.
/// `http.lowSpeed*` only applies to HTTP remotes; Buildkite checkouts use SSH.
const GIT_SSH_COMMAND: &str =
    "ssh -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=15 -o ServerAliveCountMax=2";

/// Inactivity on stdout/stderr after which a still-running child is treated as stalled.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// One subprocess invocation, represented as data so tests can inject a
/// captured runner instead of executing programs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub program: String,
    pub args: Vec<String>,
}

impl Command {
    #[must_use]
    pub fn new(program: impl Into<String>, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

/// Output captured from a subprocess invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Failure to start or communicate with a command runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerError {
    message: String,
}

impl RunnerError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RunnerError {}

/// Synchronous subprocess seam for release-state queries.
///
/// This deliberately stays local to the release crate: Boss's similarly
/// named runner is asynchronous and Tokio-backed, while Cube's is coupled to
/// its command invocation and error types. Neither is a suitable dependency
/// for this deterministic, synchronous library boundary. Process execution
/// itself is [`process_runner`], which already has process-group kill and a
/// bounded drain.
pub trait CommandRunner {
    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError>;

    /// Runs `command` with an upper-bound wall-clock timeout.
    ///
    /// Test fixtures inherit the default implementation; production runners
    /// kill the subprocess when the deadline expires.
    fn run_with_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, timeout, None)
    }

    /// Runs `command` with an overall timeout and optional stall (no-output) timeout.
    fn run_with_timeouts(
        &self,
        command: &Command,
        _timeout: Duration,
        _stall: Option<Duration>,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        self.run(command)
    }

    /// Downloads one HTTP resource with connect, stall, and overall timeouts.
    fn download_file(&self, request: &DownloadRequest) -> std::result::Result<(), RunnerError> {
        download_with_retry(request).map_err(RunnerError::new)
    }

    /// Waits between retry attempts. Production runners use the default;
    /// fixtures override it to keep tests deterministic and fast.
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Production command runner for the release CLI.
#[derive(Debug, Default)]
pub struct ProcessCommandRunner;

impl CommandRunner for ProcessCommandRunner {
    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, Duration::from_secs(60), None)
    }

    fn run_with_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, timeout, Some(STALL_TIMEOUT))
    }

    fn run_with_timeouts(
        &self,
        command: &Command,
        timeout: Duration,
        stall: Option<Duration>,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        let mut cmd = std_command(command);
        let output = run_bounded(&mut cmd, timeout, stall)
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn std_command(command: &Command) -> std::process::Command {
    let mut cmd = std::process::Command::new(&command.program);
    for arg in effective_args(command) {
        cmd.arg(arg);
    }
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        cmd.env("GIT_SSH_COMMAND", GIT_SSH_COMMAND);
    }
    cmd
}

fn run_bounded(
    cmd: &mut std::process::Command,
    timeout: Duration,
    stall: Option<Duration>,
) -> std::io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        process_runner::output_blocking_timeout_in_group_with_stall(cmd, timeout, stall, |_| {})
    }
    #[cfg(not(unix))]
    {
        let _ = stall;
        process_runner::output_blocking_timeout(cmd, timeout)
    }
}

fn effective_args(command: &Command) -> Vec<String> {
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        let mut args = vec![
            "-c".to_owned(),
            "http.lowSpeedLimit=1".to_owned(),
            "-c".to_owned(),
            "http.lowSpeedTime=30".to_owned(),
            "-c".to_owned(),
            format!("core.sshCommand={GIT_SSH_COMMAND}"),
        ];
        args.extend(command.args.iter().cloned());
        args
    } else {
        command.args.clone()
    }
}

fn is_git_network_subcommand(args: &[String]) -> bool {
    args.first()
        .is_some_and(|sub| matches!(sub.as_str(), "fetch" | "ls-remote" | "push" | "clone"))
}

/// Runs `command` with `timeout` up to `attempts` times, sleeping
/// `base_backoff * attempt` between failed attempts.
pub fn retry_command(
    runner: &impl CommandRunner,
    label: &str,
    command: &Command,
    timeout: Duration,
    attempts: usize,
    base_backoff: Duration,
) -> std::result::Result<CommandOutput, String> {
    retry_command_with_stall(
        runner,
        label,
        command,
        timeout,
        Some(STALL_TIMEOUT),
        attempts,
        base_backoff,
    )
}

/// Like [`retry_command`], with an explicit stall timeout.
pub fn retry_command_with_stall(
    runner: &impl CommandRunner,
    label: &str,
    command: &Command,
    timeout: Duration,
    stall: Option<Duration>,
    attempts: usize,
    base_backoff: Duration,
) -> std::result::Result<CommandOutput, String> {
    let attempts = attempts.max(1);
    let mut last_error = String::new();
    for attempt in 1..=attempts {
        match runner.run_with_timeouts(command, timeout, stall) {
            Ok(output) if output.success => return Ok(output),
            Ok(output) => {
                let detail = output.stderr.trim();
                last_error = if detail.is_empty() {
                    format!("{} exited unsuccessfully", display_command(command))
                } else {
                    detail.to_owned()
                };
            }
            Err(error) => last_error = error.to_string(),
        }
        if attempt < attempts {
            let delay = base_backoff.saturating_mul(attempt as u32);
            eprintln!(
                "{label} attempt {attempt}/{attempts} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    Err(format!("{label} failed after {attempts} attempts: {last_error}"))
}

fn display_command(command: &Command) -> String {
    std::iter::once(command.program.as_str())
        .chain(command.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn process_runner_enforces_subprocess_timeout() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("sleep", ["5"]);
        let err = runner
            .run_with_timeouts(&cmd, Duration::from_millis(80), None)
            .expect_err("sleep 5 must time out");
        assert!(
            err.to_string().contains("timed out") || err.to_string().contains("exceeded"),
            "{err}"
        );
    }

    #[test]
    fn process_runner_returns_output_before_timeout() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("echo", ["ok"]);
        let out = runner
            .run_with_timeout(&cmd, Duration::from_secs(5))
            .expect("echo should succeed");
        assert!(out.success);
        assert_eq!(out.stdout.trim(), "ok");
    }

    #[test]
    fn process_runner_returns_promptly_when_a_descendant_holds_the_pipe() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("sh", ["-c", "sleep 60 & sleep 60"]);
        let started = Instant::now();
        let err = runner
            .run_with_timeouts(&cmd, Duration::from_millis(200), None)
            .expect_err("orphaned sleep must time out");
        assert!(
            err.to_string().contains("timed out")
                || err.to_string().contains("exceeded")
                || err.to_string().contains("stalled"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "pipe drain hung: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn process_runner_enforces_stall_timeout_before_overall_deadline() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("sleep", ["30"]);
        let started = Instant::now();
        let err = runner
            .run_with_timeouts(&cmd, Duration::from_secs(30), Some(Duration::from_millis(200)))
            .expect_err("silent sleep must stall");
        assert!(err.to_string().contains("stalled"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "stall waited for overall timeout: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn git_network_commands_get_http_and_ssh_timeouts() {
        let args = effective_args(&Command::new("git", ["fetch", "--unshallow", "origin"]));
        assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedLimit=1"));
        assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedTime=30"));
        assert!(
            args.windows(2).any(|w| w[0] == "-c"
                && w[1].starts_with("core.sshCommand=ssh ")
                && w[1].contains("ConnectTimeout=30")),
            "{args:?}"
        );
        assert_eq!(&args[args.len() - 3..], ["fetch", "--unshallow", "origin"]);
    }
}
