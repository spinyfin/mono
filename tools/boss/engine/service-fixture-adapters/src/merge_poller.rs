//! Adapters instantiated against production poller and contract types.
use async_trait::async_trait;
pub use boss_engine_merge_poller::*;
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::FrontendEvent;
use std::ops::Deref;
use tokio::sync::Mutex;

boss_merge_poller_fixture_recipes::stub_probe!(boss_engine_merge_poller);
boss_execution_fixture_recipes::recording_publisher!();
boss_merge_poller_fixture_recipes::deferred_admission!(
    boss_engine_merge_poller,
    boss_observation_contracts,
    boss_work_db,
    RecordingPublisher
);
