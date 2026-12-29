pub mod history;

use std::time::{Duration, SystemTime};

/// SSH keepalive and connect-timeout options appended to an existing ssh
/// command. `http.lowSpeed*` only applies to HTTP remotes; Buildkite checkouts
/// use SSH.
const SSH_KEEPALIVE_OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "ConnectTimeout=30",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=2",
];

/// Inactivity on stdout/stderr after which a still-running child is treated as stalled.
/// Applied only to commands that stream output; silent transfers (`gh release
/// upload`, or `gh api` posting an asset to the uploads host) and `git
/// ls-remote` use the overall timeout alone.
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

    #[must_use]
    pub fn line(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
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

impl CommandOutput {
    #[must_use]
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            success: true,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[must_use]
    pub fn ok_stderr(stderr: impl Into<String>) -> Self {
        Self {
            success: true,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    #[must_use]
    pub fn failed() -> Self {
        Self {
            success: false,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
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

/// Synchronous subprocess execution, clock, and retry seam.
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

    /// Stream non-secret output directly to the terminal. Runners that do not
    /// override this return an error rather than silently capturing and
    /// discarding the output.
    fn run_streaming(&self, _command: &Command, _timeout: Duration) -> Result<bool, RunnerError> {
        Err(RunnerError::new(
            "this command runner does not support streaming output",
        ))
    }

    /// Waits between retry attempts. Production runners use the default;
    /// fixtures override it to keep tests deterministic and fast.
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// The current wall-clock time, for callers that record dates. Fixtures
    /// override it to keep those dates deterministic.
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Production subprocess runner: bounded capture and terminal streaming.
#[derive(Debug, Default)]
pub struct ProcessCommandRunner;

impl CommandRunner for ProcessCommandRunner {
    fn run_streaming(&self, command: &Command, timeout: Duration) -> Result<bool, RunnerError> {
        let mut cmd = std::process::Command::new(&command.program);
        cmd.args(&command.args);
        process_runner::status_blocking_timeout_in_group(&mut cmd, timeout, Some(process_runner::TERM_GRACE))
            .map(|status| status.success())
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))
    }

    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, Duration::from_secs(60), None)
    }

    fn run_with_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, timeout, None)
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

pub fn std_command(command: &Command) -> std::process::Command {
    let mut cmd = std::process::Command::new(&command.program);
    for arg in effective_args(command) {
        cmd.arg(arg);
    }
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        cmd.env("GIT_SSH_COMMAND", resolved_git_ssh_command(command));
    }
    cmd
}

pub fn run_bounded(
    cmd: &mut std::process::Command,
    timeout: Duration,
    stall: Option<Duration>,
) -> std::io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        process_runner::output_blocking_timeout_in_group_with_stall(
            cmd,
            timeout,
            stall,
            Some(process_runner::TERM_GRACE),
            |_| {},
        )
    }
    #[cfg(not(unix))]
    {
        let _ = stall;
        process_runner::output_blocking_timeout(cmd, timeout)
    }
}

fn effective_args(command: &Command) -> Vec<String> {
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        let ssh = resolved_git_ssh_command(command);
        let mut args = vec![
            "-c".to_owned(),
            "http.lowSpeedLimit=1".to_owned(),
            "-c".to_owned(),
            "http.lowSpeedTime=30".to_owned(),
            "-c".to_owned(),
            format!("core.sshCommand={ssh}"),
        ];
        let offset = git_subcommand_offset(&command.args);
        args.extend(command.args[..offset].iter().cloned());
        let mut rest = command.args[offset..].iter().cloned();
        if let Some(sub) = rest.next() {
            let add_progress =
                git_subcommand_supports_progress(&sub) && !command.args.iter().any(|arg| arg == "--progress");
            args.push(sub);
            if add_progress {
                args.push("--progress".to_owned());
            }
            args.extend(rest);
        }
        args
    } else {
        command.args.clone()
    }
}

fn git_subcommand_offset(args: &[String]) -> usize {
    if args.first().is_some_and(|arg| arg == "-C") {
        2
    } else {
        0
    }
}

fn is_git_network_subcommand(args: &[String]) -> bool {
    args.get(git_subcommand_offset(args))
        .is_some_and(|sub| matches!(sub.as_str(), "fetch" | "ls-remote" | "push" | "clone"))
}

fn git_subcommand_supports_progress(subcommand: &str) -> bool {
    matches!(subcommand, "fetch" | "push" | "clone")
}

fn is_git_ls_remote(command: &Command) -> bool {
    command.program == "git"
        && command
            .args
            .get(git_subcommand_offset(&command.args))
            .is_some_and(|sub| sub == "ls-remote")
}

fn is_gh_release_upload(command: &Command) -> bool {
    command.program == "gh"
        && command
            .args
            .windows(2)
            .any(|window| window[0] == "release" && window[1] == "upload")
}

/// `gh api` posting an asset body to GitHub's uploads host: as silent as
/// `gh release upload` while the file streams.
fn is_gh_api_asset_upload(command: &Command) -> bool {
    command.program == "gh"
        && command.args.first().is_some_and(|arg| arg == "api")
        && command
            .args
            .iter()
            .any(|arg| arg.starts_with("https://uploads.github.com/"))
}

/// Output-inactivity stall is only a progress signal when the child writes
/// stdout/stderr. `gh release upload` is silent with piped stdio and
/// `git ls-remote` does not support `--progress` (printing nothing until the
/// server replies), so both use the overall timeout plus transport keepalives
/// alone. Git fetch/push/clone get `--progress` (forced onto stderr even
/// without a TTY) and SSH keepalives.
pub fn stall_timeout_for(command: &Command) -> Option<Duration> {
    if is_gh_release_upload(command) || is_gh_api_asset_upload(command) || is_git_ls_remote(command) {
        None
    } else {
        Some(STALL_TIMEOUT)
    }
}

fn resolved_git_ssh_command(command: &Command) -> String {
    let env_command = std::env::var("GIT_SSH_COMMAND").ok();
    let core_command = if env_command.as_ref().is_none_or(|value| value.trim().is_empty()) {
        core_ssh_command(command)
    } else {
        None
    };
    merge_git_ssh_command(env_command.as_deref(), core_command.as_deref())
}

fn core_ssh_command(command: &Command) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(&command.args[..git_subcommand_offset(&command.args)])
        .args(["config", "--get", "core.sshCommand"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn merge_git_ssh_command(env_command: Option<&str>, core_command: Option<&str>) -> String {
    let base = env_command
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| core_command.map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("ssh");
    append_ssh_keepalive_options(base)
}

fn append_ssh_keepalive_options(base: &str) -> String {
    let mut command = base.to_owned();
    for option in SSH_KEEPALIVE_OPTIONS {
        if !ssh_option_present(&command, option) {
            command.push_str(" -o ");
            command.push_str(option);
        }
    }
    command
}

fn ssh_option_present(command: &str, option: &str) -> bool {
    let name = option.split('=').next().unwrap_or(option);
    let prefixed = format!("-o {option}");
    let prefixed_name = format!("-o {name}=");
    let glued = format!("-o{option}");
    let glued_name = format!("-o{name}=");
    command
        .split_whitespace()
        .any(|part| part == option || part == glued || part.starts_with(&glued_name))
        || command.contains(&prefixed)
        || command.contains(&prefixed_name)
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
        stall_timeout_for(command),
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
mod tests;
