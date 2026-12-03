//! Read-only network checks execute on the worker host under fixed stage bounds.
use boss_engine_network_verification::{Endpoint, Prober, SystemProber};
use boss_protocol_spoke::v1::{CommandResult, NetworkProbeResult, ResultCode, command_result};

pub async fn execute(command_id: &str, addresses: &[String], not_after_ms: i64, now_ms: i64) -> CommandResult {
    execute_with(
        command_id,
        addresses,
        not_after_ms,
        now_ms,
        std::sync::Arc::new(SystemProber::default()),
    )
    .await
}

async fn execute_with<P: Prober + 'static>(
    command_id: &str,
    addresses: &[String],
    not_after_ms: i64,
    now_ms: i64,
    prober: std::sync::Arc<P>,
) -> CommandResult {
    let mut result = CommandResult {
        command_id: command_id.into(),
        code: ResultCode::Rejected.into(),
        reason: "invalid network probe endpoint".into(),
        value: None,
    };
    let endpoints: Option<Vec<_>> = addresses.iter().map(|address| Endpoint::from_key(address)).collect();
    let Some(endpoints) = endpoints.filter(|endpoints| !endpoints.is_empty() && endpoints.len() <= 8) else {
        return result;
    };
    let remaining = not_after_ms.saturating_sub(now_ms);
    result.reason = "network probe command expired".into();
    if remaining <= 0 {
        return result;
    }
    // Probe this bounded batch concurrently under the command deadline.
    let mut probes = tokio::task::JoinSet::new();
    for endpoint in endpoints {
        let prober = prober.clone();
        probes.spawn(async move { prober.probe(&endpoint).await });
    }
    let collect = async {
        let mut evidence = Vec::new();
        while let Some(joined) = probes.join_next().await {
            evidence.push(serde_json::to_string(&joined.ok()?).ok()?);
        }
        Some(evidence)
    };
    let evidence_json = match tokio::time::timeout(std::time::Duration::from_millis(remaining as u64), collect).await {
        Ok(Some(evidence)) => evidence,
        Ok(None) => {
            result.reason = "network probe task failed".into();
            return result;
        }
        Err(_) => {
            result.reason = "network probe batch deadline exceeded".into();
            return result;
        }
    };
    result.code = ResultCode::Ok.into();
    result.reason.clear();
    result.value = Some(command_result::Value::NetworkProbe(NetworkProbeResult {
        evidence_json,
    }));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Panicking;
    impl Prober for Panicking {
        async fn probe(&self, _: &Endpoint) -> boss_engine_network_verification::EndpointProbe {
            panic!("injected probe failure")
        }
    }
    #[tokio::test]
    async fn panic_is_distinct_from_expiry_and_oversized_batch_is_rejected() {
        let addresses = vec!["host://localhost".to_owned()];
        let result = execute_with("panic", &addresses, 1000, 0, std::sync::Arc::new(Panicking)).await;
        assert_eq!(result.code, ResultCode::Rejected as i32);
        assert_eq!(result.reason, "network probe task failed");
        assert!(result.value.is_none());
        let result = execute("large", &vec![addresses[0].clone(); 9], 1000, 0).await;
        assert_eq!(result.reason, "invalid network probe endpoint");
    }
}
