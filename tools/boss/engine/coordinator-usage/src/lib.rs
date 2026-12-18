//! Coordinator session token usage capture behind a pluggable source interface.
//!
//! Compiles the existing `coordinator_usage` source paths in place on top of
//! `boss_run_cost_capture`, receiving coordinator transcript and generation
//! paths plus prepared usage facts from its callers instead of importing
//! runtime handoff or background-coordinator modules.

#[path = "../../core/src/coordinator_usage.rs"]
mod coordinator_usage;

pub use coordinator_usage::*;
