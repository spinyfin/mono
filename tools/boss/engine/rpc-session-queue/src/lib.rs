//! Bounded session queues and topic fanout, independent of app/server state.
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, InvalidationClass, TopicEventPayload};
use session_queue::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify, oneshot};

pub mod session_queue;

pub mod session_write;

pub mod session_end;

pub mod read_freshness;

pub mod frontend_metrics;

mod frontend_event_kind;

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
