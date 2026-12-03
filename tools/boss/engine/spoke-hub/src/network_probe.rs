//! Host-scoped probing over the existing authenticated command stream.
use crate::HubStream;
use boss_protocol_spoke::v1::{Command, NetworkProbe, ResultCode, command, command_result};
use boss_spoke_stream::{CommandOutcome, store::CommandAdmission};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, PartialEq, Eq)]
pub enum NetworkProbeOutcome {
    Evidence(Vec<String>),
    Invalid(String),
    Unavailable,
}

impl HubStream {
    /// Return only evidence collected on this host. Transport failure is no
    /// evidence about the requested endpoint. A fresh command ID prevents a
    /// durable result from an earlier pass being mistaken for a current probe.
    pub async fn network_probe(&self, host: &str, endpoints: Vec<String>) -> NetworkProbeOutcome {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return NetworkProbeOutcome::Unavailable;
        };
        let command = Command {
            sequence: 0,
            command_id: format!("network-probe-{}", now.as_nanos()),
            run: None,
            not_after_unix_ms: (now.as_millis().min(i64::MAX as u128) as i64).saturating_add(35_000),
            body: Some(command::Body::NetworkProbe(NetworkProbe { endpoints })),
        };
        let result = match self
            .manager()
            .command(host, CommandAdmission::Recovery, command, Duration::from_secs(35))
            .await
        {
            Ok(result) => result,
            Err(CommandOutcome::Invalid) => {
                return NetworkProbeOutcome::Invalid(
                    "host does not support the network probe contract or command is invalid".into(),
                );
            }
            Err(_) => return NetworkProbeOutcome::Unavailable,
        };
        if result.code != ResultCode::Ok as i32 {
            return NetworkProbeOutcome::Invalid(format!("probe rejected: {}", result.reason));
        }
        match result.value {
            Some(command_result::Value::NetworkProbe(probe)) => {
                if probe
                    .evidence_json
                    .iter()
                    .any(|json| serde_json::from_str::<serde_json::Value>(json).is_err())
                {
                    NetworkProbeOutcome::Invalid("unparseable probe evidence JSON".into())
                } else {
                    NetworkProbeOutcome::Evidence(probe.evidence_json)
                }
            }
            _ => NetworkProbeOutcome::Invalid("probe result has no network evidence".into()),
        }
    }
}
