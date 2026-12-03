use super::*;
use crate::admission::{self, AdmissionFailure, AdmissionOutcome, AdmissionReport};
use std::time::Instant;

impl GrokQuotaProbe {
    pub(super) async fn admission(&self, model: &str) -> AdmissionReport {
        self.admission_with_timeout(model, crate::DEFAULT_PROBE_TIMEOUT).await
    }

    pub(crate) async fn admission_with_timeout(&self, model: &str, timeout: std::time::Duration) -> AdmissionReport {
        let started = Instant::now();
        let mut requests = 0;
        let result = tokio::time::timeout(timeout, async {
            let mut refreshed = false;
            let bearer = match self.resolve_bearer(&mut refreshed).await {
                Ok(bearer) => bearer,
                Err(error) => {
                    return AdmissionOutcome::Failed(if error.kind == DriverQuotaFailureKind::NotAuthenticated {
                        AdmissionFailure::Authentication
                    } else {
                        AdmissionFailure::Unknown
                    });
                }
            };
            // One minimal inference, with no automatic retry. A billing GET
            // cannot establish that shorter or model-specific limits allow work.
            requests += 1;
            let response = boss_http_retry::http_client()
                .post(format!("{}/chat/completions", self.base_url.trim_end_matches('/')))
                .bearer_auth(&bearer.token)
                .header("User-Agent", USER_AGENT)
                .json(
                    &serde_json::json!({"model":model,"messages":[{"role":"user","content":"Reply OK."}],
                    "max_tokens":1,"stream":false}),
                )
                .send()
                .await;
            let Ok(response) = response else {
                return AdmissionOutcome::Failed(AdmissionFailure::Network);
            };
            let status = response.status().as_u16();
            let reset = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    s.parse::<i64>()
                        .ok()
                        .filter(|n| *n >= 0)
                        .and_then(|n| crate::now_epoch_s().checked_add(n))
                        .or_else(|| chrono::DateTime::parse_from_rfc2822(s).ok().map(|d| d.timestamp()))
                });
            match response.text().await {
                Ok(body) => admission::grok(status, &body, reset),
                Err(_) => AdmissionOutcome::Failed(AdmissionFailure::Network),
            }
        })
        .await;
        AdmissionReport::new(
            result.unwrap_or(AdmissionOutcome::Failed(AdmissionFailure::Timeout)),
            requests,
            started,
        )
    }
}
