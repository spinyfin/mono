//! Independent behavior suite for dispatch coordinator admission: pools,
//! overflow, focus mode, pause gates, progression pool, claimed dispatch,
//! launch during dispatch, lease-pending occupancy, and the rebase hold.
//!
//! Links the compiled `boss_engine_runtime` (`:runtime_test_support`) and
//! `boss_engine_test_support` fixture rlibs rather than compiling runtime
//! sources directly. The `coordinator_tests` wrapper module preserves the
//! pre-split libtest names byte-for-byte.

#[path = "../src/coordinator_tests"]
mod coordinator_tests {
    mod helpers {
        pub(super) use boss_engine_test_support::coordinator::*;
    }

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
}
