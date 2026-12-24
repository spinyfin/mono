//! Portable capture routing. No engine state, background polling, or GUI launch.
mod config;
mod journal;
mod router;
mod transfer;

pub use config::{ConfigFiles, Host, Inventory};
pub use journal::{COMPLETED_RETENTION_MS, MAX_MAPPINGS};
pub use router::{
    AdmissionFailure, NotSubmitted, OutcomeUnknown, Router, RoutingTelemetry, Telemetry, TransferTelemetry,
};
pub use transfer::Upload;

use anyhow::Result;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const CHUNK_BYTES: usize = 256 * 1024;

/// Canonical hyphenated lowercase spelling used as the journal key.
pub fn request_uuid(id: &str) -> Result<String> {
    Ok(uuid::Uuid::parse_str(id)?.hyphenated().to_string())
}

pub(crate) async fn bounded<T>(deadline: Instant, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout_at(deadline.min(Instant::now() + RPC_TIMEOUT), future).await?
}

pub(crate) async fn backoff(attempt: u32, deadline: Instant) -> Result<()> {
    anyhow::ensure!(Instant::now() < deadline, "capture operation deadline exceeded");
    let delay = boss_backoff::exponential_delay(Duration::from_millis(100), Duration::from_millis(3200), attempt);
    tokio::time::sleep_until(deadline.min(Instant::now() + boss_backoff::equal_jitter(delay))).await;
    Ok(())
}
