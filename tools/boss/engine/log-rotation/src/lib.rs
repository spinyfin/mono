//! Bounded, size-rotated append-only log files for the engine.
//!
//! - [`rotating_file`]: the generic [`rotating_file::RotatingFileWriter`]
//!   shared by the engine's text log and trace file.
//! - [`trace_rotation`]: `engine-trace.jsonl` rotation policy and its
//!   `BOSS_ENGINE_TRACE_MAX_*` configuration.
//!
//! Kept out of `boss-engine` so a change here rebuilds and retests only this
//! crate.

pub mod rotating_file;
pub mod trace_rotation;
