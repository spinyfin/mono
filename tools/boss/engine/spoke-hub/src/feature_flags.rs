//! Push the engine's feature-flag override file onto connected spokes.
use crate::HubStream;
use boss_protocol_spoke::v1::{Command, FeatureFlags, command};
use boss_spoke_stream::{CommandOutcome, store::CommandAdmission};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

impl HubStream {
    /// Best-effort replica update on every currently connected spoke. Old
    /// spokes reject the command as unsupported; the next PreToolUse then
    /// keeps the previous replica (fail-closed if none exists).
    pub async fn push_feature_flags(&self, toml: Vec<u8>) {
        let hosts = self.manager().connected_host_ids().await;
        for host in hosts {
            let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                continue;
            };
            let command = Command {
                sequence: 0,
                command_id: format!("feature-flags-{}", now.as_nanos()),
                run: None,
                not_after_unix_ms: (now.as_millis().min(i64::MAX as u128) as i64).saturating_add(15_000),
                body: Some(command::Body::FeatureFlags(FeatureFlags { toml: toml.clone() })),
            };
            match self
                .manager()
                .command(&host, CommandAdmission::Recovery, command, Duration::from_secs(15))
                .await
            {
                Ok(_) => {}
                Err(CommandOutcome::Invalid) => {
                    tracing::debug!(host, "spoke rejected feature-flags command (unsupported)");
                }
                Err(error) => {
                    tracing::debug!(host, error = %error, "feature-flags replica push failed");
                }
            }
        }
    }
}
