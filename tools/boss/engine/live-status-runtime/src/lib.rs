//! Live worker status summarization, per-slot refresh loop, and refresh
//! liveness policy.
//!
//! Runtime-specific liveness probes (`WorkDb`, `stale_worker_sweep`,
//! `durable_liveness`) are injected from `boss-engine-runtime` through
//! [`worker_refresh_liveness::WorkerRefreshObserver`].

pub mod live_status;
pub mod live_status_loop;
pub mod worker_refresh_liveness;
