use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

impl CodexQuotaProbe {
    pub(super) async fn admission(&self, model: &str) -> AdmissionReport {
        let started = Instant::now();
        let program = self.program.clone();
        let timeout = self.timeout;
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
            .request(METHOD_RATE_LIMITS, serde_json::json!({}))
        })
        .await;
        let outcome = match result {
            Ok(Ok(value)) => admission::codex(&value, model),
            Ok(Err(AppServerError::NotFound { .. })) => AdmissionOutcome::Failed(AdmissionFailure::NotInstalled),
            Ok(Err(AppServerError::Timeout { .. })) => AdmissionOutcome::Failed(AdmissionFailure::Timeout),
            Ok(Err(AppServerError::Rpc { message, .. })) if is_auth_error(&message) => {
                AdmissionOutcome::Failed(AdmissionFailure::Authentication)
            }
            Ok(Err(AppServerError::Spawn { .. } | AppServerError::Io { .. } | AppServerError::Closed { .. })) => {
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
    #[tokio::test]
    async fn hung_server_times_out() {
        let dir = crate::admission_transport_tests::FixtureDir::new();
        let program = dir.script("exec sleep 60");
        let probe = CodexQuotaProbe {
            program,
            timeout: std::time::Duration::from_millis(50),
        };
        assert_eq!(
            probe.admission("test-model").await.outcome,
            AdmissionOutcome::Failed(AdmissionFailure::Timeout)
        );
    }
}
