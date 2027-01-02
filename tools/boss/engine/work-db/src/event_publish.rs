//! Publish-after-commit seam for the engine event bus.
//!
//! ## Why this exists
//!
//! A state-write path typically looks like:
//!
//! ```text
//! let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
//! // ... writes ...
//! tx.commit()?;
//! ```
//!
//! If a producer called [`boss_event_bus::EventBus::publish`] before
//! `tx.commit()`, a rolled-back transaction (an early `?` return, a
//! constraint violation, a panic unwinding through the `Transaction`'s
//! `Drop`) would still have announced a state transition that never
//! actually happened. [`PendingEvents`] + [`commit_and_publish`] close that
//! window: events are staged in memory during the transaction and only
//! handed to the bus once the commit itself has returned `Ok`. If the
//! commit never happens — or fails — the staged events are simply dropped
//! along with `PendingEvents` going out of scope.
//!
//! **Publish-after-commit is the default for every producer.** The one
//! documented exception is the dependency-unblock cascade
//! (`cascade_dependents_after_prereq_status_change`, see
//! `boss_engine::dep_unblock_sweep`), which legitimately acts *inside* the
//! transaction it's part of; that path should additionally stage a
//! post-commit `DependencyPrereqsSatisfied` event here for other bus
//! subscribers rather than publish in-txn itself.
//!
//! Execution-terminal transitions in `work/` stage through
//! `stage_execution_terminal` and commit via [`commit_and_publish`];
//! host-disable transitions publish directly (no enclosing transaction).
//! Decision-terminal provenance is staged with [`PendingEvents::push_audit`]
//! and flushed onto a [`DispatchEventSink`] only after commit.

use std::sync::OnceLock;

use boss_dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use boss_event_bus::{Event, EventBus};

static ENGINE_AUDIT_SINK: OnceLock<fn(&str, &serde_json::Value)> = OnceLock::new();

/// Install the process-wide writer for staged engine-audit records.
/// Records are dropped until a writer is installed; engine startup does
/// not currently register one. Dispatch-sink publication is independent.
pub fn set_engine_audit_sink(sink: fn(&str, &serde_json::Value)) {
    let _ = ENGINE_AUDIT_SINK.set(sink);
}

pub(crate) fn emit_engine_audit(event: &str, payload: &serde_json::Value) {
    if let Some(sink) = ENGINE_AUDIT_SINK.get() {
        sink(event, payload);
    }
}

/// Events staged by a state-write path for publication once its enclosing
/// DB transaction commits. Construct one per transaction, [`push`](Self::push)
/// every event the write produces, then hand it to [`commit_and_publish`]
/// alongside the `Transaction` — never call [`EventBus::publish`] directly
/// from inside a transaction.
#[derive(Debug, Default)]
pub struct PendingEvents {
    events: Vec<Event>,
    /// Engine-audit records (`event`, payload) staged the same way: written
    /// to `engine-audit.log` only once the transaction that produced them
    /// has committed, so a rolled-back cancel never claims it happened.
    audits: Vec<(String, serde_json::Value)>,
}

impl PendingEvents {
    /// An empty set of staged events.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage `event` to publish once the transaction commits.
    pub fn push(&mut self, event: Event) {
        self.events.push(event);
    }

    /// Stage an engine-audit record to write once the transaction commits.
    pub(crate) fn push_audit(&mut self, event: &str, payload: serde_json::Value) {
        self.audits.push((event.to_owned(), payload));
    }

    /// Stage every event and audit record in `other` after those already queued.
    pub fn append(&mut self, other: Self) {
        self.events.extend(other.events);
        self.audits.extend(other.audits);
    }

    /// True if nothing has been staged yet.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.audits.is_empty()
    }

    /// Consume `self`, yielding every staged event. For the rare
    /// non-transactional producer that has no `Transaction` to hand
    /// [`commit_and_publish`] — its single `Connection::execute` write
    /// already auto-committed, so there's nothing left to gate the
    /// publish on; the caller publishes each event immediately instead.
    ///
    /// Staged audit records are written here too: the caller's write has
    /// already committed, so there is nothing left to wait for.
    pub(crate) fn into_events(self) -> Vec<Event> {
        let mut pending = self;
        pending.flush_audits(&boss_dispatch_events::NoopDispatchEventSink);
        pending.events
    }

    /// Write staged audits and dispatch events, then publish bus events.
    /// Callers that already committed (or never had a transaction) use this
    /// instead of [`commit_and_publish`].
    pub fn flush(self, bus: &EventBus, sink: &dyn DispatchEventSink) {
        let mut pending = self;
        pending.flush_audits(sink);
        for event in pending.events {
            bus.publish(event);
        }
    }

    fn flush_audits(&mut self, sink: &dyn DispatchEventSink) {
        for (event, payload) in &self.audits {
            emit_engine_audit(event, payload);
            if matches!(event.as_str(), "execution_cancelled" | "execution_abandoned") {
                emit_decision_dispatch(sink, payload);
            }
        }
    }
}

fn emit_decision_dispatch(sink: &dyn DispatchEventSink, payload: &serde_json::Value) {
    let Some(execution_id) = payload.get("execution_id").and_then(|value| value.as_str()) else {
        return;
    };
    let mut details = payload.clone();
    if details.get("chain_root_id").and_then(|value| value.as_str()).is_some() {
        details["reason"] = serde_json::json!("parent_pr_merged");
    }
    let mut event = DispatchEvent::new(Stage::ExecutionCancelled, Outcome::Ok, execution_id).with_details(details);
    if let Some(work_item_id) = payload.get("work_item_id").and_then(|value| value.as_str()) {
        event = event.with_work_item(work_item_id);
    }
    sink.emit_sync(event);
}

/// Commit `tx`, and only if the commit succeeds, publish every event staged
/// in `pending` onto `bus`. Returns the commit's own `Result` unchanged —
/// on `Err`, `pending` is dropped without publishing anything, exactly as a
/// rolled-back transaction should never have announced a transition that
/// didn't happen.
///
/// Decision provenance is flushed onto a no-op dispatch sink. Callers that
/// attach a real sink use [`commit_and_publish_with_sink`].
pub fn commit_and_publish(
    tx: rusqlite::Transaction<'_>,
    pending: PendingEvents,
    bus: &EventBus,
) -> rusqlite::Result<()> {
    commit_and_publish_with_sink(tx, pending, bus, &boss_dispatch_events::NoopDispatchEventSink)
}

/// Commit `tx`, and only if the commit succeeds, publish every event staged
/// in `pending` onto `bus` and write decision provenance to `sink`.
pub(crate) fn commit_and_publish_with_sink(
    tx: rusqlite::Transaction<'_>,
    mut pending: PendingEvents,
    bus: &EventBus,
    sink: &dyn DispatchEventSink,
) -> rusqlite::Result<()> {
    pending
        .events
        .extend(crate::question_dedup::drain_promotion_board_events(&tx)?);
    tx.commit()?;
    tracing::debug!(target: "work_write_timing", boundary = "commit");
    pending.flush(bus, sink);
    Ok(())
}

#[cfg(test)]
mod tests {
    use boss_event_bus::TopicFilter;
    use rusqlite::{Connection, TransactionBehavior};

    use super::*;

    fn open_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", [])
            .expect("create table");
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT, product_id TEXT);
            CREATE TABLE question_promotion_notifications (work_item_id TEXT PRIMARY KEY);",
        )
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn decision_provenance_reaches_dispatch_only_after_commit() {
        let mut conn = open_conn();
        let bus = EventBus::new();
        let sink = boss_dispatch_events::RecordingDispatchEventSink::new();
        let payload = serde_json::json!({
            "execution_id": "exec-decision", "work_item_id": "task-decision",
            "to_status": "abandoned", "source": "scheduler_preemption",
            "actor": "scheduler", "reason": "higher priority work needs this slot",
        });
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
            CREATE TABLE parent (id INTEGER PRIMARY KEY);
            CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("INSERT INTO child VALUES (999)", []).unwrap();
        let mut pending = PendingEvents::new();
        pending.push_audit("execution_abandoned", payload.clone());
        assert!(commit_and_publish_with_sink(tx, pending, &bus, &sink).is_err());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM child", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(sink.events().await.is_empty(), "rolled-back provenance must not escape");
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        pending.push_audit("execution_abandoned", payload);
        commit_and_publish_with_sink(tx, pending, &bus, &sink).unwrap();
        let events = sink.events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].execution_id, "exec-decision");
        assert_eq!(events[0].details["source"], "scheduler_preemption");
        assert_eq!(events[0].details["actor"], "scheduler");
        assert_eq!(events[0].details["reason"], "higher priority work needs this slot");
        assert_eq!(events[0].details["to_status"], "abandoned");
    }

    #[tokio::test]
    async fn every_decision_in_a_bulk_commit_reaches_the_sink() {
        let mut conn = open_conn();
        let bus = EventBus::new();
        let sink = boss_dispatch_events::RecordingDispatchEventSink::new();
        let tx = conn.transaction().unwrap();
        let mut pending = PendingEvents::new();
        // The in-process bus mailbox is 256; a post-commit sink must keep
        // every decision even when a single commit stages more than that.
        let count = 300;
        for i in 0..count {
            pending.push_audit(
                "execution_cancelled",
                serde_json::json!({
                    "execution_id": format!("exec-{i}"),
                    "work_item_id": format!("task-{i}"),
                    "to_status": "cancelled",
                    "source": "stranded_execution_sweep",
                    "actor": "stranded_execution_sweep",
                    "reason": format!("sweep item {i}"),
                }),
            );
        }
        commit_and_publish_with_sink(tx, pending, &bus, &sink).unwrap();
        let events = sink.events().await;
        assert_eq!(events.len(), count);
        assert_eq!(events[0].execution_id, "exec-0");
        assert_eq!(events[count - 1].execution_id, format!("exec-{}", count - 1));
    }

    #[tokio::test]
    async fn publishes_after_successful_commit() {
        let mut conn = open_conn();
        let bus = EventBus::new();
        let mut sub = bus.subscribe(TopicFilter::all());

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("open txn");
        tx.execute("INSERT INTO t (id) VALUES (1)", []).expect("insert");
        let mut pending = PendingEvents::new();
        pending.push(Event::DispatchReady);
        commit_and_publish(tx, pending, &bus).expect("commit");

        let event = sub.recv().await.expect("event delivered after commit");
        assert_eq!(event, Event::DispatchReady);
    }

    #[tokio::test]
    async fn drops_events_when_commit_never_runs() {
        // Simulate a state-write path that stages events but bails out
        // (an early `?` return, or a panic unwinding) before ever calling
        // `commit_and_publish`. The transaction rolls back on drop and the
        // staged events are discarded with `pending` — nothing is published.
        let mut conn = open_conn();
        let bus = EventBus::new();
        let mut sub = bus.subscribe(TopicFilter::all());

        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("open txn");
            tx.execute("INSERT INTO t (id) VALUES (2)", []).expect("insert");
            let mut pending = PendingEvents::new();
            pending.push(Event::DispatchReady);
            assert!(!pending.is_empty());
            // `tx` and `pending` both drop here without `commit_and_publish`.
        }

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(rows, 0, "rolled-back insert must not be visible");

        bus.publish(Event::HostDisabled {
            host_id: "unrelated".to_string(),
        });
        let event = sub.recv().await.expect("unrelated event still delivered");
        assert_eq!(
            event,
            Event::HostDisabled {
                host_id: "unrelated".to_string()
            },
            "only the unrelated post-rollback publish should arrive; the staged DispatchReady must never appear"
        );
    }

    #[tokio::test]
    async fn drops_events_when_commit_fails() {
        // Force `tx.commit()` itself to return `Err` (a deferred foreign-key
        // violation, checked at COMMIT rather than at the offending INSERT)
        // and assert `commit_and_publish` propagates the error without
        // publishing the staged event.
        let mut conn = open_conn();
        conn.execute("PRAGMA foreign_keys = ON", [])
            .expect("enable foreign keys");
        conn.execute("CREATE TABLE parent (id INTEGER PRIMARY KEY)", [])
            .expect("create parent table");
        conn.execute(
            "CREATE TABLE child (
                id INTEGER PRIMARY KEY,
                parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED
            )",
            [],
        )
        .expect("create child table");

        let bus = EventBus::new();
        let mut sub = bus.subscribe(TopicFilter::all());

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("open txn");
        tx.execute("INSERT INTO child (id, parent_id) VALUES (1, 999)", [])
            .expect("deferred FK insert succeeds inside the txn");
        let mut pending = PendingEvents::new();
        pending.push(Event::DispatchReady);

        let result = commit_and_publish(tx, pending, &bus);
        assert!(
            result.is_err(),
            "commit must fail: deferred FK violation is checked at COMMIT"
        );

        bus.publish(Event::HostDisabled {
            host_id: "unrelated".to_string(),
        });
        let event = sub.recv().await.expect("unrelated event still delivered");
        assert_eq!(
            event,
            Event::HostDisabled {
                host_id: "unrelated".to_string()
            },
            "only the unrelated post-failure publish should arrive; the staged DispatchReady must never appear"
        );
    }
}
