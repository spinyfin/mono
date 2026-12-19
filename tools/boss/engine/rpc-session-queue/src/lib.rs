//! Bounded session queues and topic fanout, independent of app/server state.
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, InvalidationClass, TopicEventPayload};
use session_queue::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify, oneshot};

#[path = "../../app/src/app/session_queue.rs"]
pub mod session_queue;

#[path = "../../app/src/app/session_write.rs"]
pub mod session_write;

#[path = "../../app/src/app/session_end.rs"]
pub mod session_end;

#[path = "../../app/src/app/read_freshness.rs"]
pub mod read_freshness;

#[path = "../../app/src/app/frontend_metrics.rs"]
pub mod frontend_metrics;

#[path = "../../app/src/app/frontend_event_kind.rs"]
mod frontend_event_kind;

#[path = "../../app/src/app/session_flow.rs"]
pub mod session_flow;

impl boss_rpc_handler_context::ResponseSink for session_queue::SessionSink {
    fn enqueue(&self, envelope: FrontendEventEnvelope) {
        session_queue::SessionSink::enqueue(self, envelope);
    }

    fn is_closed(&self) -> bool {
        session_queue::SessionSink::is_closed(self)
    }
}

#[cfg(test)]
mod tests;
