use std::time::{Duration, SystemTime};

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

/// Synchronous subprocess seam for TestFlight commands.
///
/// This stays local to this crate: the release tool's similarly named runner
/// is coupled to GitHub uploads and R2, while process execution itself is
/// [`process_runner`].
pub trait CommandRunner {
    fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError>;

    fn run_with_timeout(&self, command: &Command, _timeout: Duration) -> Result<CommandOutput, RunnerError> {
        self.run(command)
    }

    /// Run a command whose output goes live to this process's stdout and
    /// stderr instead of being captured, and report whether it succeeded.
    /// Never use it for a command that prints secrets.
    fn run_streaming(&self, command: &Command, timeout: Duration) -> Result<bool, RunnerError>;

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Production command runner.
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

    fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError> {
        self.run_with_timeout(command, Duration::from_secs(60))
    }

    fn run_with_timeout(&self, command: &Command, timeout: Duration) -> Result<CommandOutput, RunnerError> {
        let mut cmd = std::process::Command::new(&command.program);
        cmd.args(&command.args);
        let output = run_bounded(&mut cmd, timeout)
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn run_bounded(cmd: &mut std::process::Command, timeout: Duration) -> std::io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        process_runner::output_blocking_timeout_in_group_with_stall(
            cmd,
            timeout,
            None,
            Some(process_runner::TERM_GRACE),
            |_| {},
        )
    }
    #[cfg(not(unix))]
    {
        process_runner::output_blocking_timeout(cmd, timeout)
    }
}
