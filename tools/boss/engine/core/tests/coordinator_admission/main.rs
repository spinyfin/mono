//! Independent behavior suite for dispatch coordinator admission: pools,
//! overflow, focus mode, pause gates, progression pool, claimed dispatch,
//! launch during dispatch, lease-pending occupancy, and the rebase hold.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled `boss_engine_runtime`
//! (`:runtime_test_support`) and `boss_engine_test_support` fixture rlibs
//! rather than compiling runtime sources.

mod helpers;

mod claimed_dispatch;
mod engine_rebase_hold;
mod focus_mode;
mod launch_during_dispatch;
mod lease_pending;
mod overflow;
mod pause_admission;
mod pause_all_spawns;
mod pause_bypass;
mod pool;
mod pool_contract;
mod progression_pool;
mod review_pause;
