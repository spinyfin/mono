//! Push the engine's feature-flag override file onto connected spokes.
use crate::HubStream;
use boss_protocol_spoke::{
    negotiate::feature,
    v1::{Command, FeatureFlags, command},
};
use boss_spoke_stream::{CommandOutcome, store::CommandAdmission};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, broadcast};

const PUSH_DEADLINE: Duration = Duration::from_secs(15);

impl HubStream {
    async fn host_feature_flags_lock(&self, host: &str) -> Arc<Mutex<()>> {
        let mut locks = self.feature_flags_host_locks.lock().await;
        Arc::clone(locks.entry(host.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    /// Serialized, best-effort replica push to a single host. Only sends when
    /// the spoke negotiated `feature-flags/1`; older spokes are skipped before
    /// anything is appended to the outbox. Reads `snapshot` while holding the
    /// per-host lock so back-to-back mutations cannot be appended out of order.
    pub async fn push_feature_flags_to_host<F>(&self, host: &str, snapshot: &F)
    where
        F: Fn() -> Option<(u64, Vec<u8>)>,
    {
        if self.manager().host_supports(host, feature::FEATURE_FLAGS).await != Some(true) {
            return;
        }
        let host_lock = self.host_feature_flags_lock(host).await;
        let _guard = host_lock.lock().await;
        let Some((generation, toml)) = snapshot() else {
            return;
        };
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return;
        };
        let seq = self.feature_flags_seq.fetch_add(1, Ordering::Relaxed);
        let command = Command {
            sequence: 0,
            command_id: format!("feature-flags-{}-{seq}", now.as_nanos()),
            run: None,
            not_after_unix_ms: (now.as_millis().min(i64::MAX as u128) as i64).saturating_add(15_000),
            body: Some(command::Body::FeatureFlags(FeatureFlags { toml, generation })),
        };
        match self
            .manager()
            .command(host, CommandAdmission::Recovery, command, PUSH_DEADLINE)
            .await
        {
            Ok(_) => {}
            Err(CommandOutcome::Invalid) => {
                tracing::debug!(host, "spoke did not negotiate feature-flags/1; skipping push");
            }
            Err(error) => {
                tracing::debug!(host, error = %error, "feature-flags replica push failed");
            }
        }
    }

    /// Best-effort replica update fanned out concurrently across every
    /// currently connected spoke that negotiated `feature-flags/1`. Running
    /// hosts concurrently ensures one stalled host (up to the 15s deadline)
    /// does not delay a kill-switch toggle for the others.
    pub async fn push_feature_flags<F>(&self, snapshot: F)
    where
        F: Fn() -> Option<(u64, Vec<u8>)> + Send + Sync + 'static,
    {
        let snapshot = Arc::new(snapshot);
        let hosts = self.manager().connected_host_ids().await;
        let mut tasks = tokio::task::JoinSet::new();
        for host in hosts {
            let stream = self.clone();
            let snapshot = Arc::clone(&snapshot);
            tasks.spawn(async move {
                stream.push_feature_flags_to_host(&host, snapshot.as_ref()).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    /// Push the latest override snapshot whenever a spoke that negotiated
    /// `feature-flags/1` establishes a session (initial connect, reconnect
    /// after a disconnect during a toggle, or engine restart with an override
    /// already on disk).
    pub async fn sync_feature_flags_on_connect<F>(&self, snapshot: F)
    where
        F: Fn() -> Option<(u64, Vec<u8>)> + Send + Sync + 'static,
    {
        let snapshot = Arc::new(snapshot);
        let mut connections = self.manager().subscribe_connections();
        // Catch any spoke that connected before this task subscribed.
        self.push_feature_flags({
            let snapshot = Arc::clone(&snapshot);
            move || snapshot()
        })
        .await;
        loop {
            match connections.recv().await {
                Ok(host) => {
                    let stream = self.clone();
                    let snapshot = Arc::clone(&snapshot);
                    tokio::spawn(async move {
                        stream.push_feature_flags_to_host(&host, snapshot.as_ref()).await;
                    });
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let stream = self.clone();
                    let snapshot = Arc::clone(&snapshot);
                    tokio::spawn(async move {
                        stream.push_feature_flags(move || snapshot()).await;
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}
