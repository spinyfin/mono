//! Live worker status summarization, per-slot refresh loop, and refresh
//! liveness policy.
//!
//! Compiles the existing `core/src/` live-status sources in place so edits to
//! live-status processing and its private tests do not rebuild sibling runtime
//! owners. Runtime-specific liveness probes (`WorkDb`, `stale_worker_sweep`,
//! `durable_liveness`) are injected from `boss-engine-runtime` through
//! [`worker_refresh_liveness::WorkerRefreshObserver`].

#[path = "../../core/src/live_status.rs"]
pub mod live_status;

#[path = "../../core/src/live_status_loop.rs"]
pub mod live_status_loop;

#[path = "../../core/src/worker_refresh_liveness.rs"]
pub mod worker_refresh_liveness;
