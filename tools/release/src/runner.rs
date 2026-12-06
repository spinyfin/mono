use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::http_download::{DownloadRequest, download_with_retry};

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
/// for this deterministic, synchronous library boundary.
pub trait CommandRunner {
    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError>;

    /// Runs `command` with an upper-bound wall-clock timeout.
    ///
    /// Test fixtures inherit the default implementation; production runners
    /// kill the subprocess when the deadline expires.
    fn run_with_timeout(
        &self,
        command: &Command,
        _timeout: Duration,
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
        let mut cmd = std::process::Command::new(&command.program);
        for arg in effective_args(command) {
            cmd.arg(arg);
        }
        let output = cmd
            .output()
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))?;

        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn run_with_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        let mut cmd = std::process::Command::new(&command.program);
        for arg in effective_args(command) {
            cmd.arg(arg);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_thread = std::thread::spawn(move || read_pipe(stdout_pipe));
        let stderr_thread = std::thread::spawn(move || read_pipe(stderr_pipe));

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_thread.join();
                        let _ = stderr_thread.join();
                        return Err(RunnerError::new(format!(
                            "{} timed out after {}s",
                            command.program,
                            timeout.as_secs()
                        )));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(remaining.min(Duration::from_millis(25)));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(RunnerError::new(format!(
                        "failed waiting on {}: {error}",
                        command.program
                    )));
                }
            }
        };

        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();

        Ok(CommandOutput {
            success: status.success(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

fn read_pipe<R: Read>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut reader) = pipe {
        let _ = reader.read_to_end(&mut buf);
    }
    buf
}

fn effective_args(command: &Command) -> Vec<String> {
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        let mut args = vec![
            "-c".to_owned(),
            "http.lowSpeedLimit=1".to_owned(),
            "-c".to_owned(),
            "http.lowSpeedTime=30".to_owned(),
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
    let attempts = attempts.max(1);
    let mut last_error = String::new();
    for attempt in 1..=attempts {
        match runner.run_with_timeout(command, timeout) {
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

    #[test]
    fn process_runner_enforces_subprocess_timeout() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("sleep", ["5"]);
        let err = runner
            .run_with_timeout(&cmd, Duration::from_millis(80))
            .expect_err("sleep 5 must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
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
}
