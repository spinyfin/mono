//! In-memory response recording for owner-private tests.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use boss_protocol::FrontendEventEnvelope;
use boss_rpc_handler_context::ResponseSink;

#[derive(Default)]
pub struct RecordingSink {
    events: Mutex<VecDeque<FrontendEventEnvelope>>,
    closed: AtomicBool,
    ready: tokio::sync::Notify,
}

impl ResponseSink for RecordingSink {
    fn enqueue(&self, event: FrontendEventEnvelope) {
        self.events.lock().unwrap().push_back(event);
        self.ready.notify_one();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl RecordingSink {
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.ready.notify_one();
    }

    pub fn try_next(&self) -> Option<FrontendEventEnvelope> {
        self.events.lock().unwrap().pop_front()
    }

    pub async fn next(&self) -> Option<FrontendEventEnvelope> {
        loop {
            let ready = self.ready.notified();
            if let Some(event) = self.try_next() {
                return Some(event);
            }
            if self.is_closed() {
                return None;
            }
            ready.await;
        }
    }
}

pub fn make_session_sink() -> Arc<RecordingSink> {
    Arc::new(RecordingSink::default())
}
