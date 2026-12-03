use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

fn is_network_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "network error",
        "connection refused",
        "connection reset",
        "connection closed",
        "connect error",
        "error sending request",
        "failed to connect",
        "dns error",
        "failed to lookup address",
        "name resolution",
        "network is unreachable",
        "host is unreachable",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

impl CodexQuotaProbe {
    pub(super) async fn admission(&self, model: &str) -> AdmissionReport {
        let started = Instant::now();
        let program = self.program.clone();
        let timeout = self.timeout;
        let state = std::sync::Arc::new(std::sync::Mutex::new((false, None)));
        let guard = CancelGroup(state.clone());
        let result = tokio::task::spawn_blocking(move || {
            let result = AppServer {
                program,
                extra_env: Vec::new(),
                cwd: None,
                client_info: ClientInfo {
                    name: "boss-admission-probe".into(),
                    title: None,
                    version: "1.0.0".into(),
                },
                timeout,
            }
            .request_with_on_spawn(METHOD_RATE_LIMITS, serde_json::json!({}), |pid| {
                let mut state = state.lock().unwrap();
                if state.0 {
                    #[cfg(unix)]
                    boss_command_runner::kill_process_group(pid);
                }
                state.1 = Some(pid);
            });
            state.lock().unwrap().1 = None;
            result
        })
        .await;
        drop(guard);
        let outcome = match result {
            Ok(Ok(value)) => admission::codex(&value, model),
            Ok(Err(AppServerError::NotFound { .. })) => AdmissionOutcome::Failed(AdmissionFailure::NotInstalled),
            Ok(Err(AppServerError::Timeout { .. })) => AdmissionOutcome::Failed(AdmissionFailure::Timeout),
            Ok(Err(AppServerError::Rpc { message, .. })) if is_auth_error(&message) => {
                AdmissionOutcome::Failed(AdmissionFailure::Authentication)
            }
            Ok(Err(AppServerError::Rpc { message, .. })) if is_network_error(&message) => {
                AdmissionOutcome::Failed(AdmissionFailure::Network)
            }
            Ok(Err(AppServerError::Spawn { .. } | AppServerError::Io { .. } | AppServerError::Closed { .. })) => {
                admission::unknown()
            }
            _ => admission::unknown(),
        };
        AdmissionReport::new(outcome, 1, started)
    }
}

struct CancelGroup(std::sync::Arc<std::sync::Mutex<(bool, Option<u32>)>>);
impl Drop for CancelGroup {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.0 = true;
        if let Some(pid) = state.1 {
            #[cfg(unix)]
            boss_command_runner::kill_process_group(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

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
    async fn hung_launcher_descendant_is_killed_by_deadline() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let probe = CodexQuotaProbe {
            program,
            timeout: std::time::Duration::from_millis(300),
        };
        let report = probe.admission("gpt-5.6-terra").await;
        assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
        assert!(report.elapsed < std::time::Duration::from_secs(5));
        assert_gone(&pid).await;
    }

    #[tokio::test]
    async fn timeout_with_stderr_and_config_warning_stays_timeout() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let stderr_program = dir.script("echo 'startup diagnostic' >&2\nsleep 60 & wait");
        let probe = CodexQuotaProbe {
            program: stderr_program,
            timeout: std::time::Duration::from_millis(200),
        };
        assert_eq!(
            probe.admission("gpt-5.6-terra").await.outcome,
            AdmissionOutcome::Failed(AdmissionFailure::Timeout)
        );

        let warning_program = dir.script(
            r#"
read -r init
printf '%s\n' '{"method":"configWarning","params":{"summary":"Invalid configuration","details":"missing default_permissions"}}'
printf '%s\n' '{"id":1,"result":{}}'
read -r initialized
read -r request
sleep 60 & wait
"#,
        );
        let probe = CodexQuotaProbe {
            program: warning_program,
            timeout: std::time::Duration::from_millis(200),
        };
        assert_eq!(
            probe.admission("gpt-5.6-terra").await.outcome,
            AdmissionOutcome::Failed(AdmissionFailure::Timeout)
        );
    }

    #[tokio::test]
    async fn cancellation_kills_launcher_descendant() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let task = tokio::spawn(async move { CodexQuotaProbe::with_program(program).admission("gpt-5.6-terra").await });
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
