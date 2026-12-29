//! Shared successful doubles specialized to production contracts.
use boss_execution_contracts::{CubeClient, ExecutionRunner};
use std::sync::Arc;

boss_execution_fixture_recipes::successful_execution_doubles!(boss_execution_contracts);

pub fn always_succeeds_cube() -> Arc<dyn CubeClient> {
    Arc::new(AlwaysSucceedsCube)
}
pub fn always_succeeds_runner() -> Arc<dyn ExecutionRunner> {
    Arc::new(AlwaysSucceedsRunner)
}
