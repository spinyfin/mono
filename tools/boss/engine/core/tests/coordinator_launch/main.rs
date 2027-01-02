//! Independent behavior suite for dispatch coordinator launch: dispatch,
//! automation, execution bookmarks and contracts, progression spawns,
//! credential and spawn failures, revision gating, and review launches.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled `boss_engine_runtime`
//! (`:runtime_test_support`) and `boss_engine_test_support` fixture rlibs
//! rather than compiling runtime sources.

mod helpers;

mod automation;
mod credential_failures;
mod dispatch;
mod execution_bookmarks;
mod execution_contracts;
mod local_only_driver_placement;
mod post_merge_review_dispatch;
mod pre_brief_retry;
mod pre_start_streak;
mod progression_spawn;
mod review_batch_dispatch;
mod revision_gating;
mod route_shadow;
mod spawn_failures;
