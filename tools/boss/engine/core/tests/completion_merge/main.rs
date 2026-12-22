//! Independent behavior suite for completion and merge-poller adapters:
//! the completion handler with engine collaborators, merge-poller sweeps
//! against [`CoreSweepHost`](boss_engine_runtime::merge_poller_adapters::CoreSweepHost),
//! conflict watch, review-guide validation, and review-verdict application.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled `boss_engine_runtime`
//! (`:runtime_test_support`) and `boss_engine_test_support` fixture rlibs
//! rather than compiling runtime sources.

mod completion_integration_tests;
mod merge_poller_integration_tests;
