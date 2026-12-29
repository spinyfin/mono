use release_process::CommandRunner as ProcessRunner;
pub use release_process::{
    Command, CommandOutput, RunnerError, STALL_TIMEOUT, retry_command, retry_command_with_stall,
};
use std::time::Duration;

/// Release-specific HTTP operations alongside shared subprocess execution.
pub trait CommandRunner: ProcessRunner {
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
}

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
}

impl ProcessRunner for ProcessCommandRunner {
    fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, Duration::from_secs(60), None)
    }

    fn run_with_timeout(&self, command: &Command, timeout: Duration) -> Result<CommandOutput, RunnerError> {
        self.run_with_timeouts(command, timeout, release_process::stall_timeout_for(command))
    }

    fn run_with_timeouts(
        &self,
        command: &Command,
        timeout: Duration,
        stall: Option<Duration>,
    ) -> Result<CommandOutput, RunnerError> {
        let mut cmd = release_process::std_command(command);
        // R2 keys belong to the HTTP client, never to git/gh or other subprocesses.
        cmd.env_remove("BOSS_R2_ACCESS_KEY_ID");
        cmd.env_remove("BOSS_R2_SECRET_ACCESS_KEY");
        let output = release_process::run_bounded(&mut cmd, timeout, stall)
            .map_err(|error| RunnerError::new(format!("failed to run {}: {error}", command.program)))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}
