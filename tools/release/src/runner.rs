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

    /// Sends one asset body; release orchestration owns cleanup and retries.
    fn upload_file(&self, _request: &crate::http_upload::UploadRequest) -> std::result::Result<(), RunnerError> {
        Err(RunnerError::new("this command runner does not support asset uploads"))
    }

    /// Fetches a small public HTTP resource (such as R2's `boss/latest.json`).
    /// Returns `Ok(None)` on HTTP 404.
    fn fetch_public_bytes(&self, _url: &str) -> std::result::Result<Option<Vec<u8>>, RunnerError> {
        Err(RunnerError::new(
            "this command runner does not support public HTTP reads",
        ))
    }

    /// Streams a public HTTP object to `dest`, checking `expected_size`.
    fn download_public_file(
        &self,
        _url: &str,
        _dest: &std::path::Path,
        _expected_size: u64,
    ) -> std::result::Result<(), RunnerError> {
        Err(RunnerError::new(
            "this command runner does not support public HTTP downloads",
        ))
    }

    /// Waits between retry attempts. Production runners use the default;
    /// fixtures override it to keep tests deterministic and fast.
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// The current wall-clock time, used to date the claim a run records on a
    /// draft release. Fixtures override it to keep those dates deterministic.
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Production command runner for the release CLI.
#[derive(Debug, Default)]
pub struct ProcessCommandRunner;

impl CommandRunner for ProcessCommandRunner {
    fn upload_file(&self, request: &crate::http_upload::UploadRequest) -> std::result::Result<(), RunnerError> {
        crate::http_upload::upload_once(request).map_err(RunnerError::new)
    }

    fn fetch_public_bytes(&self, url: &str) -> std::result::Result<Option<Vec<u8>>, RunnerError> {
        crate::r2::public::fetch_bytes(url).map_err(|error| RunnerError::new(format!("{error:#}")))
    }

    fn download_public_file(
        &self,
        url: &str,
        dest: &std::path::Path,
        expected_size: u64,
    ) -> std::result::Result<(), RunnerError> {
        crate::r2::public::download_file(url, dest, expected_size)
            .map_err(|error| RunnerError::new(format!("{error:#}")))
    }

    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, Duration::from_secs(60), None)
    }

    fn run_with_timeout(
        &self,
        command: &Command,
        timeout: Duration,
    ) -> std::result::Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, timeout, stall_timeout_for(command))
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
    // R2 keys belong to the HTTP client, never to git/gh or other subprocesses.
    cmd.env_remove("BOSS_R2_ACCESS_KEY_ID");
    cmd.env_remove("BOSS_R2_SECRET_ACCESS_KEY");
    for arg in effective_args(command) {
        cmd.arg(arg);
    }
    if command.program == "git" && is_git_network_subcommand(&command.args) {
        cmd.env("GIT_SSH_COMMAND", resolved_git_ssh_command());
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
        let ssh = resolved_git_ssh_command();
        let mut args = vec![
            "-c".to_owned(),
            "http.lowSpeedLimit=1".to_owned(),
            "-c".to_owned(),
            "http.lowSpeedTime=30".to_owned(),
            "-c".to_owned(),
            format!("core.sshCommand={ssh}"),
        ];
        let mut rest = command.args.iter().cloned();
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

fn is_git_network_subcommand(args: &[String]) -> bool {
    args.first()
        .is_some_and(|sub| matches!(sub.as_str(), "fetch" | "ls-remote" | "push" | "clone"))
}

fn git_subcommand_supports_progress(subcommand: &str) -> bool {
    matches!(subcommand, "fetch" | "push" | "clone")
}

fn is_git_ls_remote(command: &Command) -> bool {
    command.program == "git" && command.args.first().is_some_and(|sub| sub == "ls-remote")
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
fn stall_timeout_for(command: &Command) -> Option<Duration> {
    if is_gh_release_upload(command) || is_gh_api_asset_upload(command) || is_git_ls_remote(command) {
        None
    } else {
        Some(STALL_TIMEOUT)
    }
}

fn resolved_git_ssh_command() -> String {
    let env_command = std::env::var("GIT_SSH_COMMAND").ok();
    let core_command = if env_command.as_ref().is_none_or(|value| value.trim().is_empty()) {
        core_ssh_command()
    } else {
        None
    };
    merge_git_ssh_command(env_command.as_deref(), core_command.as_deref())
}

fn core_ssh_command() -> Option<String> {
    let output = std::process::Command::new("git")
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
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1].starts_with("core.sshCommand=") && w[1].contains("ConnectTimeout=30")),
            "{args:?}"
        );
        assert_eq!(
            &args[args.len() - 4..],
            ["fetch", "--progress", "--unshallow", "origin"]
        );
    }

    #[test]
    fn silent_child_succeeds_when_stall_is_disabled() {
        let runner = ProcessCommandRunner;
        let cmd = Command::new("sleep", ["0.4"]);
        let out = runner
            .run_with_timeouts(&cmd, Duration::from_secs(5), None)
            .expect("silent sleep must succeed when stall is disabled");
        assert!(out.success);
    }

    #[test]
    fn gh_release_upload_does_not_use_output_inactivity_stall() {
        let upload = Command::new("gh", ["release", "upload", "tag", "asset", "--clobber"]);
        assert_eq!(stall_timeout_for(&upload), None);
        let api_upload = Command::new(
            "gh",
            [
                "api",
                "-X",
                "POST",
                "https://uploads.github.com/repos/o/r/releases/7/assets?name=a",
                "--input",
                "asset",
            ],
        );
        assert_eq!(stall_timeout_for(&api_upload), None);
        let api_read = Command::new("gh", ["api", "repos/o/r/releases/7"]);
        assert_eq!(stall_timeout_for(&api_read), Some(STALL_TIMEOUT));
        let view = Command::new("gh", ["release", "view", "tag"]);
        assert_eq!(stall_timeout_for(&view), Some(STALL_TIMEOUT));
        let fetch = Command::new("git", ["fetch", "--tags", "origin"]);
        assert_eq!(stall_timeout_for(&fetch), Some(STALL_TIMEOUT));
    }

    #[test]
    fn git_ssh_command_appends_keepalives_to_existing_value() {
        let merged = merge_git_ssh_command(
            Some("ssh -i /tmp/deploy-key -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes"),
            None,
        );
        assert!(merged.starts_with("ssh -i /tmp/deploy-key"), "{merged}");
        assert!(merged.contains("IdentitiesOnly=yes"), "{merged}");
        assert!(merged.contains("StrictHostKeyChecking=yes"), "{merged}");
        assert!(merged.contains("ServerAliveInterval=15"), "{merged}");
        assert!(merged.contains("ConnectTimeout=30"), "{merged}");
        assert!(merged.contains("BatchMode=yes"), "{merged}");
        assert!(merged.contains("ServerAliveCountMax=2"), "{merged}");
    }

    #[test]
    fn git_ssh_command_does_not_duplicate_existing_options() {
        let merged = merge_git_ssh_command(Some("ssh -o ConnectTimeout=10 -o ServerAliveInterval=5"), None);
        assert_eq!(merged.matches("ConnectTimeout=").count(), 1, "{merged}");
        assert!(merged.contains("ConnectTimeout=10"), "{merged}");
        assert_eq!(merged.matches("ServerAliveInterval=").count(), 1, "{merged}");
    }

    #[test]
    fn git_ssh_command_uses_core_when_env_is_unset() {
        let merged = merge_git_ssh_command(None, Some("ssh -i /tmp/from-config"));
        assert!(merged.starts_with("ssh -i /tmp/from-config"), "{merged}");
        assert!(merged.contains("ServerAliveInterval=15"), "{merged}");
    }

    #[test]
    fn git_ls_remote_omits_progress_and_keeps_transport_timeouts() {
        let cmd = Command::new("git", ["ls-remote", "--tags", "origin", "refs/tags/boss-v*"]);
        let args = effective_args(&cmd);
        assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedLimit=1"));
        assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "http.lowSpeedTime=30"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1].starts_with("core.sshCommand=") && w[1].contains("ConnectTimeout=30")),
            "{args:?}"
        );
        assert!(!args.iter().any(|arg| arg == "--progress"), "{args:?}");
        assert_eq!(
            &args[args.len() - 4..],
            ["ls-remote", "--tags", "origin", "refs/tags/boss-v*"]
        );
        assert_eq!(stall_timeout_for(&cmd), None);
    }

    #[test]
    fn process_runner_runs_real_git_ls_remote_against_local_bare_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = dir.path().join("remote.git");
        let work = dir.path().join("work");
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed with {status}");
        };
        let bare_str = bare.to_str().expect("utf8 path");
        let work_str = work.to_str().expect("utf8 path");
        run_git(&["init", "--bare", bare_str]);
        run_git(&["init", work_str]);
        run_git(&["-C", work_str, "config", "user.email", "test@example.com"]);
        run_git(&["-C", work_str, "config", "user.name", "Test"]);
        run_git(&["-C", work_str, "commit", "--allow-empty", "-m", "initial"]);
        run_git(&["-C", work_str, "tag", "boss-v0.1.0"]);
        run_git(&["-C", work_str, "push", bare_str, "refs/tags/boss-v0.1.0"]);

        let runner = ProcessCommandRunner;
        let cmd = Command::new("git", ["ls-remote", "--tags", bare_str, "refs/tags/boss-v*"]);
        let out = runner
            .run_with_timeout(&cmd, Duration::from_secs(10))
            .expect("git ls-remote should succeed");
        assert!(out.success, "stderr: {}", out.stderr);
        assert!(out.stdout.contains("refs/tags/boss-v0.1.0"), "stdout: {}", out.stdout);
    }

    #[test]
    fn git_network_child_environment_includes_merged_ssh_command() {
        let cmd = std_command(&Command::new("git", ["fetch", "origin"]));
        let ssh = cmd
            .get_envs()
            .find(|(name, _)| *name == "GIT_SSH_COMMAND")
            .and_then(|(_, value)| value)
            .expect("GIT_SSH_COMMAND must be set on git fetch");
        let ssh = ssh.to_string_lossy();
        assert!(ssh.contains("ServerAliveInterval=15"), "{ssh}");
        assert!(ssh.contains("ConnectTimeout=30"), "{ssh}");
    }
}
