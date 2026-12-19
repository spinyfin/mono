//! Coordinator session token usage capture behind a pluggable source interface.
//!
//! Builds on `boss_run_cost_capture`, receiving coordinator transcript and
//! generation paths plus prepared usage facts from its callers instead of
//! importing runtime handoff or background-coordinator modules.

mod coordinator_usage;

pub use coordinator_usage::*;
