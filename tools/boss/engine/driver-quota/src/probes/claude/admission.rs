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
        let state = std::sync::Arc::new(std::sync::Mutex::new((false, None)));
        let guard = CancelGroup(state.clone());
        let output = tokio::task::spawn_blocking(move || {
            let result = boss_command_runner::output_blocking_timeout_in_group(&mut command, timeout, |pid| {
                let mut state = state.lock().unwrap();
                if state.0 {
                    boss_command_runner::kill_process_group(pid);
                }
                state.1 = Some(pid);
            });
            state.lock().unwrap().1 = None;
            result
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

// Dropping the async caller kills the group even while the blocking runner is
// starting it; that runner remains responsible for reaping the direct child.
struct CancelGroup(std::sync::Arc<std::sync::Mutex<(bool, Option<u32>)>>);
impl Drop for CancelGroup {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.0 = true;
        if let Some(pid) = state.1 {
            boss_command_runner::kill_process_group(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn alive(pid: &str) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    async fn assert_gone(path: &std::path::Path) {
        let pid = std::fs::read_to_string(path).unwrap();
        for _ in 0..250 {
            if !alive(pid.trim()) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!alive(pid.trim()), "descendant survived probe cleanup");
    }

    #[tokio::test]
    async fn stalled_launcher_descendant_is_killed_by_deadline() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let report = ClaudeQuotaProbe::with_program(program)
            .admission_with_timeout("test-model", std::time::Duration::from_millis(500))
            .await;
        assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
        assert!(report.elapsed < std::time::Duration::from_secs(5));
        assert_gone(&pid).await;
    }

    #[tokio::test]
    async fn cancellation_kills_launcher_descendant() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let task = tokio::spawn(async move { ClaudeQuotaProbe::with_program(program).admission("test-model").await });
        for _ in 0..250 {
            if pid.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(pid.exists());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_gone(&pid).await;
    }
}
