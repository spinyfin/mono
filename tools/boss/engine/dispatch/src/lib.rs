//! Dispatch coordinator: admission, in-flight tracking, spillover and the
//! scheduling loop that turns `ready` executions into running workers.
//!
//! Atomic SQL claims stay in `boss_work_db`. Runner, host, completion and
//! lifecycle behaviour arrive through the `boss_execution_contracts`
//! interfaces the composition root injects, so this crate depends on no runner
//! or completion implementation and never on the engine runtime that consumes
//! it.

pub mod coordinator;
pub mod dispatch_inflight;
pub mod dispatch_metrics;
mod dispatch_spillover;
pub mod flags;

// Short aliases for the storage, metrics and host crates so coordinator
// sources can refer to them as `crate::work`, `crate::metrics`, ...
use boss_conflict_diagnosis as conflict_diagnosis;
use boss_dispatch_events as dispatch_events;
use boss_host_execution::{cube as cube_commands, cube_op_budget};
use boss_metrics as metrics;

/// Production storage. Unit tests also re-export helpers from the small
/// `work-db-test-support` crate so they share the production [`boss_work_db::WorkDb`]
/// type. The compatibility `dispatch_test_support` library still aliases the
/// legacy `work_db_test_support` variant.
mod work {
    pub use boss_work_db::*;
    #[cfg(test)]
    pub use boss_work_db_test_support as test_support;
    #[cfg(test)]
    pub use boss_work_db_test_support::FakePrStateChecker;
}
