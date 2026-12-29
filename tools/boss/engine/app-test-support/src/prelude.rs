//! Suite prelude so each frontend/session module can keep `use super::*;`.

pub use std::sync::Arc;
pub use std::time::{Duration, Instant};

pub use anyhow::Result;
pub use tempfile::TempDir;
pub use tokio::sync::oneshot;

pub use boss_event_bus::{Event, EventKind, TopicFilter};
pub use boss_protocol::{
    EngineToAppRequest, EngineToAppResponse, FrontendEvent, FrontendEventEnvelope, FrontendRequest, TopicEventPayload,
};
pub use boss_work_db::WorkDb;
pub use boss_work_db::test_support::{
    create_test_chore_manual, create_test_product_named, create_test_product_with_repo,
};
