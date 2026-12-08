use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

impl ClaudeQuotaProbe {
    pub(super) async fn admission(&self, model: &str) -> AdmissionReport {
        self.admission_with_timeout(model, crate::DEFAULT_PROBE_TIMEOUT).await
    }

    async fn admission_with_timeout(&self, model: &str, timeout: std::time::Duration) -> AdmissionReport {
        let started = Instant::now();
        let mut command = std::process::Command::new(&self.program);
        command
            .args([
                "-p",
                "Reply OK.",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                model,
                "--tools",
                "",
                "--max-turns",
                "1",
                "--no-session-persistence",
                "--setting-sources",
                "",
                "--settings",
                r#"{"disableAllHooks":true}"#,
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--system-prompt",
                "Reply OK.",
            ])
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "8");
        for key in CLAUDE_UNSET_ENV_VARS {
            command.env_remove(key);
        }
        let state = crate::admission_cancel::CancelHandle::default();
        let guard = state.guard();
        let output = tokio::task::spawn_blocking(move || {
            boss_command_runner::output_blocking_timeout_in_group_with_lifecycle(
                &mut command,
                timeout,
                |pid| state.on_spawn(pid),
                || state.before_reap(),
            )
        })
        .await;
        drop(guard);
        let outcome = match output {
            Ok(Ok(output)) => {
                let outcome = admission::claude(&String::from_utf8_lossy(&output.stdout));
                if !output.status.success() && outcome == AdmissionOutcome::Verified {
                    admission::unknown()
                } else {
                    outcome
                }
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                AdmissionOutcome::Failed(AdmissionFailure::NotInstalled)
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::TimedOut => {
                AdmissionOutcome::Failed(AdmissionFailure::Timeout)
            }
            Ok(Err(_)) | Err(_) => admission::unknown(),
        };
        AdmissionReport::new(outcome, 1, started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission_transport_tests::assert_gone;

    #[tokio::test]
    async fn stalled_launcher_descendant_is_killed_by_deadline() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let task = tokio::spawn(async move {
            ClaudeQuotaProbe::with_program(program)
                .admission_with_timeout("test-model", std::time::Duration::from_secs(3))
                .await
        });
        crate::admission_transport_tests::wait_for_pid_file(&pid).await;
        let report = task.await.unwrap();
        assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
        assert!(report.elapsed < std::time::Duration::from_secs(10));
        assert_gone(&pid).await;
    }

    #[tokio::test]
    async fn cancellation_kills_launcher_descendant() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let task = tokio::spawn(async move { ClaudeQuotaProbe::with_program(program).admission("test-model").await });
        crate::admission_transport_tests::wait_for_pid_file(&pid).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_gone(&pid).await;
    }
}
