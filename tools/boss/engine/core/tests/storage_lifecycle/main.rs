//! Independent storage lifecycle orchestration suite.

use boss_engine_runtime::{
    automation_triage, completion, cost_report, driver, host_timing, live_worker_state, project_postmortem_sweep,
    run_cost, work,
};
use boss_engine_test_support as test_support;

mod storage_orchestration_tests;
