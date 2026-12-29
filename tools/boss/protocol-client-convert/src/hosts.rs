//! Lossless host snapshots and provisioning outcomes shared by both endpoints.

use boss_protocol::{HostCapabilitySnapshot, HostSnapshot, WrapperPushOutcome};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

pub fn host_to_proto(host: &HostSnapshot) -> proto::Host {
    proto::Host {
        id: host.id.clone(),
        ssh_target: host.ssh_target.clone(),
        pool_size: host.pool_size,
        enabled: host.enabled,
        last_seen_at: host.last_seen_at.clone(),
        last_error_text: host.last_error_text.clone(),
        consecutive_failures: host.consecutive_failures,
        created_at: host.created_at.clone(),
        capabilities: host
            .capabilities
            .iter()
            .map(|cap| proto::HostCapability {
                capability: cap.capability.clone(),
                source: cap.source.clone(),
            })
            .collect(),
    }
}

pub fn host_from_proto(host: proto::Host) -> HostSnapshot {
    HostSnapshot {
        id: host.id,
        ssh_target: host.ssh_target,
        pool_size: host.pool_size,
        enabled: host.enabled,
        last_seen_at: host.last_seen_at,
        last_error_text: host.last_error_text,
        consecutive_failures: host.consecutive_failures,
        created_at: host.created_at,
        capabilities: host
            .capabilities
            .into_iter()
            .map(|cap| HostCapabilitySnapshot {
                capability: cap.capability,
                source: cap.source,
            })
            .collect(),
    }
}

pub fn wrapper_push_to_proto(outcome: &WrapperPushOutcome) -> proto::WrapperPushOutcome {
    use proto::wrapper_push_outcome::Outcome;
    let outcome = match outcome {
        WrapperPushOutcome::Ok { version, capabilities } => Outcome::Ok(proto::WrapperPushSuccess {
            version: version.clone(),
            capabilities: capabilities.clone(),
        }),
        WrapperPushOutcome::Skipped { reason } => {
            Outcome::Skipped(proto::WrapperPushSkipped { reason: reason.clone() })
        }
        WrapperPushOutcome::Failed { kind, detail } => Outcome::Failed(proto::WrapperPushFailure {
            kind: kind.clone(),
            detail: detail.clone(),
        }),
    };
    proto::WrapperPushOutcome { outcome: Some(outcome) }
}

pub fn wrapper_push_from_proto(outcome: proto::WrapperPushOutcome) -> Result<WrapperPushOutcome, ConvertError> {
    use proto::wrapper_push_outcome::Outcome;
    Ok(
        match outcome
            .outcome
            .ok_or(ConvertError::MissingField("wrapper_push.outcome"))?
        {
            Outcome::Ok(ok) => WrapperPushOutcome::Ok {
                version: ok.version,
                capabilities: ok.capabilities,
            },
            Outcome::Skipped(skipped) => WrapperPushOutcome::Skipped { reason: skipped.reason },
            Outcome::Failed(failed) => WrapperPushOutcome::Failed {
                kind: failed.kind,
                detail: failed.detail,
            },
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_round_trip_preserves_optional_values_and_capability_sources() {
        let mut host = HostSnapshot::builder()
            .id("remote")
            .pool_size(3)
            .enabled(false)
            .consecutive_failures(4)
            .created_at("2026-12-28T00:00:00Z")
            .capabilities(vec![
                HostCapabilitySnapshot {
                    capability: "os=linux".into(),
                    source: "auto".into(),
                },
                HostCapabilitySnapshot {
                    capability: "rack=west".into(),
                    source: "user".into(),
                },
            ])
            .build();
        assert_eq!(host_from_proto(host_to_proto(&host)), host);
        host.ssh_target = Some("user@remote".into());
        host.last_seen_at = Some("1234567890".into());
        host.last_error_text = Some(String::new());
        assert_eq!(host_from_proto(host_to_proto(&host)), host);
    }

    #[test]
    fn provisioning_outcomes_round_trip_and_require_a_variant() {
        for outcome in [
            WrapperPushOutcome::Ok {
                version: "engine-version".into(),
                capabilities: vec!["os=linux".into()],
            },
            WrapperPushOutcome::Skipped {
                reason: "fixture".into(),
            },
            WrapperPushOutcome::Failed {
                kind: "connection_lost".into(),
                detail: "SSH refused".into(),
            },
        ] {
            assert_eq!(
                wrapper_push_from_proto(wrapper_push_to_proto(&outcome)).unwrap(),
                outcome
            );
        }
        assert_eq!(
            wrapper_push_from_proto(proto::WrapperPushOutcome::default()),
            Err(ConvertError::MissingField("wrapper_push.outcome"))
        );
    }
}
