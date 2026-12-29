//! Independent behavior suite for dispatch coordinator recovery: preserved
//! work, predecessor and lease handling, positioning, restaging, conflict
//! workspace deferral, and recovery.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled `boss_engine_runtime`
//! (`:runtime_test_support`) and `boss_engine_test_support` fixture rlibs
//! rather than compiling runtime sources.

mod helpers;

mod answer_agent_positioning;
mod blocked_workspace;
mod conflict_workspace;
mod ended_pr_review_positioning;
mod lease_retry;
mod live_writer_deferral;
mod positioning_refusal;
mod predecessor_lease_hold;
mod preserved_work;
mod recovery;
mod recovery_fresh_start;
mod recovery_restage;
mod stacked_restore_retry;
mod unverified_local_workers;
