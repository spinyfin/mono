//! Independent conflict reconciliation behavior suite.
use boss_engine_runtime::{
    conflict_remediation, coordinator, feature_flags, merge_poller, merge_poller_adapters, trunk_merge, work,
    work_dependencies,
};
use boss_engine_test_support as test_support;
use boss_execution_contracts::stub_cube_client;

mod conflict_watch;
