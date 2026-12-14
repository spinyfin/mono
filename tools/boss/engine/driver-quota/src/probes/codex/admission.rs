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
        let state = crate::admission_cancel::CancelHandle::default();
        let guard = state.guard();
        let result = tokio::task::spawn_blocking(move || {
            AppServer {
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
            .request_with_lifecycle(
                METHOD_RATE_LIMITS,
                serde_json::json!({}),
                |pid| state.on_spawn(pid),
                || state.before_reap(),
            )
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
            _ => admission::unknown(),
        };
        AdmissionReport::new(outcome, 1, started)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::admission_transport_tests::assert_gone;

    #[tokio::test]
    async fn hung_launcher_descendant_is_killed_by_deadline() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let pid = dir.0.join("descendant");
        let program = dir.script(&format!("sleep 60 & echo $! > '{}'; wait", pid.display()));
        let probe = CodexQuotaProbe {
            program,
            timeout: std::time::Duration::from_secs(3),
        };
        let task = tokio::spawn(async move { probe.admission("gpt-5.6-terra").await });
        crate::admission_transport_tests::wait_for_pid_file(&pid).await;
        let report = task.await.unwrap();
        assert_eq!(report.outcome, AdmissionOutcome::Failed(AdmissionFailure::Timeout));
        assert!(report.elapsed < std::time::Duration::from_secs(10));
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
        crate::admission_transport_tests::wait_for_pid_file(&pid).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_gone(&pid).await;
    }
}
