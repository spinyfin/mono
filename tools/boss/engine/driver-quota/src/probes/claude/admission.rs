use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

impl ClaudeQuotaProbe {
    pub(super) async fn admission(&self, model: &str) -> AdmissionReport {
        self.admission_with_timeout(model, crate::DEFAULT_PROBE_TIMEOUT).await
    }

    async fn admission_with_timeout(&self, model: &str, timeout: std::time::Duration) -> AdmissionReport {
        let started = Instant::now();
        let mut command = tokio::process::Command::new(&self.program);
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
            .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "8")
            .kill_on_drop(true);
        for key in CLAUDE_UNSET_ENV_VARS {
            command.env_remove(key);
        }
        let outcome = match tokio::time::timeout(timeout, command.output()).await {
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
            Ok(Err(_)) => admission::unknown(),
            Err(_) => AdmissionOutcome::Failed(AdmissionFailure::Timeout),
        };
        AdmissionReport::new(outcome, 1, started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stalled_child_is_killed_by_deadline() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let program = dir.script("exec sleep 60");
        let report = ClaudeQuotaProbe::with_program(program)
            .admission_with_timeout("test-model", std::time::Duration::from_millis(50))
            .await;
        assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
        assert!(report.elapsed < std::time::Duration::from_secs(5));
    }
}
