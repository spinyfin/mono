//! Engine counter / gauge metrics framework.
//!
//! Declaring a new metric is a one- or two-line change at the call
//! site via [`register_counter!`] / [`register_gauge!`]. Values are
//! held in in-memory atomics for the hot path and flushed to a
//! [`MetricsStore`] every 30 seconds (and on graceful shutdown). On
//! engine startup the framework reads the persisted rows back so
//! monotonic counter totals are continuous across restarts.
//!
//! Per the framework design (see
//! `tools/boss/docs/designs/engine-counter-metrics-framework.md`,
//! §"Risks / open questions" item 7) the [`Registry`] is plumbed
//! explicitly as `Arc<Registry>` rather than stashed in a global —
//! every call site takes a `&Registry` so unit tests can construct a
//! local registry without leaking state across tests.
//!
//! # Crate boundary
//!
//! The registry, primitives, declaration macros and row types live
//! one level down in `boss-engine-metrics-registry` — a deliberately
//! narrow crate (storage + declaration only) so that touching a
//! metric doesn't rebuild `boss-engine`, the largest Rust target in
//! the repo. This crate re-exports that vocabulary and adds the flush
//! / rehydrate machinery on top. The persistence layer talks to
//! storage through the [`MetricsStore`] trait, which `boss_work_db`'s
//! `WorkDb` implements. That keeps the dependency edge one-directional
//! (`boss_engine` -> `boss_work_db` -> `boss_metrics` -> `boss_engine_metrics_registry`).
//!
//! Registering the engine's own handles is the engine's job: see
//! `boss_engine::metrics_init::init_all`, which must name every
//! module that declares a handle.

pub mod persistence;
pub mod store;
pub mod sweep;

pub use boss_engine_metrics_registry::{
    CounterHandle, CounterSnapshot, DeclaredMetric, GaugeHandle, GaugeSnapshot, Registry, declared_metrics, now_ms,
    register_counter, register_gauge, validate_name,
};
pub use persistence::{FLUSH_INTERVAL, flush_all, seed_from_db, spawn_flush_task};
pub use store::{MetricsCounterRow, MetricsGaugeRow, MetricsStore};

pub mod population_progress;
pub mod population_timing;

/// Lowercase and replace any character outside the registry's
/// allowed charset (`a-z 0-9 . _`) with `_`, so an arbitrary
/// `product_id` or `conflict_class` can't produce an invalid dynamic
/// metric name or let two distinct products collide on one counter.
///
/// Shared by every per-product dynamic-counter call site (the merge poller,
/// speculative conflict prediction, stacked-PR structuring, answer-agent
/// observability) so they sanitize identically.
pub fn sanitize_metric_name_component(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "_".to_owned()
    } else {
        sanitized
    }
}
