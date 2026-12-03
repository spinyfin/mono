use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

impl CodexQuotaProbe {
    pub(super) async fn admission(&self, _model: &str) -> AdmissionReport {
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
            Ok(Ok(value)) => admission::codex(&value),
            Ok(Err(AppServerError::NotFound { .. })) => AdmissionOutcome::Failed(AdmissionFailure::NotInstalled),
            Ok(Err(AppServerError::Timeout { .. })) => AdmissionOutcome::Failed(AdmissionFailure::Timeout),
            Ok(Err(AppServerError::Rpc { message, .. })) if message.contains("auth") || message.contains("login") => {
                AdmissionOutcome::Failed(AdmissionFailure::Authentication)
            }
            _ => admission::unknown(),
        };
        AdmissionReport::new(outcome, 1, started)
    }
}
