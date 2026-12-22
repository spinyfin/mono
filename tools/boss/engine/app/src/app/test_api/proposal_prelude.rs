//! Shared imports for the two proposal suites.
pub use super::background_confinement;
pub use super::proposal_fixtures::*;
pub use super::proposal_server::*;
pub use super::{
    Dispatch, PeerClass, ServeDependencies, ServeOverrides, frontend_metrics, handle_frontend_connection,
    handle_request, make_session_sink, serve_with_overrides, tmux_stub, worker_events,
};
pub use anyhow::Result;
pub use boss_engine_runtime::config::RuntimeConfig;
pub use boss_engine_runtime::events_socket::peer_pid;
pub use boss_engine_runtime::test_support::*;
pub use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
pub use boss_execution_contracts::CubeClient;
pub use boss_protocol::{
    FrontendEvent, FrontendEventEnvelope, FrontendRequest, ProbeDeliveryState, TopicEventPayload, WorkerEvent,
};
pub use boss_rpc_session_queue::session_queue::*;
pub use boss_work_db::{ExecutionKind, ExecutionStatus, Task, TaskStatus, WorkDb, WorkItem};
pub use std::path::{Path, PathBuf};
pub use std::sync::atomic::Ordering;
pub use std::sync::{Arc, Mutex as StdMutex};
pub use std::time::{Duration, Instant};
pub use tokio::net::UnixStream;
pub use tokio::sync::oneshot;
pub use tokio::time::timeout;
