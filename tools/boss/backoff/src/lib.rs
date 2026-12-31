//! Thin re-export of [`spinyfin_backoff`] for Boss crates.
//!
//! Keeps existing `boss-backoff` consumers unchanged without pulling HTTP
//! dependencies into them.

pub use spinyfin_backoff::{equal_jitter, equal_jitter_at, exponential_delay, jitter, jitter_at};
