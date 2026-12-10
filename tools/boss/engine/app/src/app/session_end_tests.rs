use super::*;
use crate::app::{EnqueueOutcome, MAX_SESSION_QUEUE, STUCK_CLIENT_AGE_MS, SessionSink};
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, TopicEventPayload};
use std::io::{Error, ErrorKind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;

fn sink() -> (SessionSink, oneshot::Receiver<()>) {
    let (tx, rx) = oneshot::channel();
    (SessionSink::new(tx, crate::app::frontend_metrics::test_registry()), rx)
}

fn topic_push(topic: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::push(FrontendEvent::TopicEvent {
        topic: topic.to_owned(),
        revision: 1,
        origin_session_id: String::new(),
        origin_request_id: None,
        event: TopicEventPayload::ResyncRequired,
    })
}

#[test]
fn read_errors_split_into_peer_reset_and_genuine_failures() {
    for kind in [ErrorKind::ConnectionReset, ErrorKind::ConnectionAborted] {
        assert_eq!(
            SessionEndReason::from_read_error(&Error::from(kind)),
            SessionEndReason::PeerReset
        );
    }
    for kind in [ErrorKind::InvalidData, ErrorKind::UnexpectedEof, ErrorKind::Other] {
        assert_eq!(
            SessionEndReason::from_read_error(&Error::from(kind)),
            SessionEndReason::ReadError
        );
    }
}

#[test]
fn write_errors_split_into_stalled_and_failed() {
    assert_eq!(
        SessionEndReason::from_write_error(&Error::from(ErrorKind::TimedOut)),
        SessionEndReason::WriteStalled
    );
    for kind in [ErrorKind::BrokenPipe, ErrorKind::ConnectionReset, ErrorKind::Other] {
        assert_eq!(
            SessionEndReason::from_write_error(&Error::from(kind)),
            SessionEndReason::WriteFailed
        );
    }
}

#[test]
fn reason_names_are_distinct_and_say_who_ended_the_session() {
    let all = [
        SessionEndReason::PeerClosed,
        SessionEndReason::PeerReset,
        SessionEndReason::ReadError,
        SessionEndReason::SlowConsumer,
        SessionEndReason::WriteStalled,
        SessionEndReason::WriteFailed,
        SessionEndReason::AppSessionWedged,
        SessionEndReason::WriterStopped,
    ];
    let names: std::collections::HashSet<_> = all.iter().map(|reason| reason.as_str()).collect();
    assert_eq!(names.len(), all.len());
    let engine_initiated: Vec<_> = all
        .iter()
        .filter(|reason| reason.engine_initiated())
        .map(|reason| reason.as_str())
        .collect();
    assert_eq!(
        engine_initiated,
        [
            "slow_consumer",
            "write_stalled",
            "write_failed",
            "app_session_wedged",
            "writer_stopped"
        ]
    );
}

#[test]
fn first_shutdown_reason_wins_over_the_writer_exit_echo() {
    let (sink, mut rx) = sink();
    assert_eq!(sink.shutdown_reason(), None);
    sink.trigger_shutdown(SessionEndReason::WriteFailed);
    // The writer task's exit path always triggers shutdown again.
    sink.trigger_shutdown(SessionEndReason::WriterStopped);
    assert_eq!(sink.shutdown_reason(), Some(SessionEndReason::WriteFailed));
    assert!(rx.try_recv().is_ok(), "the reader loop is woken exactly once");
}

#[test]
fn a_stuck_full_queue_records_slow_consumer() {
    let (sink, mut rx) = sink();
    for i in 0..MAX_SESSION_QUEUE {
        assert_eq!(
            sink.enqueue(topic_push(&format!("topic-{i}"))),
            EnqueueOutcome::Enqueued
        );
    }
    sink.queue
        .lock()
        .unwrap()
        .backdate_oldest_bulk_entry(STUCK_CLIENT_AGE_MS + 1);
    assert_eq!(sink.enqueue(topic_push("stuck")), EnqueueOutcome::Slow);
    assert_eq!(sink.shutdown_reason(), Some(SessionEndReason::SlowConsumer));
    assert!(rx.try_recv().is_ok());
}

#[test]
fn peer_identity_names_the_process_and_tier() {
    assert_eq!(peer_process_name(None), None);
    let own = peer_process_name(Some(std::process::id() as libc::pid_t)).expect("own process has a name");
    assert!(!own.is_empty());
    assert_eq!(peer_tier(&PeerClass::Other), "other");
    assert_eq!(peer_tier(&PeerClass::BackgroundCoordinator), "background_coordinator");
    assert_eq!(
        peer_tier(&PeerClass::Worker {
            run_id: "run".to_owned()
        }),
        "worker"
    );
    assert_eq!(
        peer_tier(&PeerClass::Progression {
            run_id: "run".to_owned()
        }),
        "progression"
    );
}

/// The writer task's exit path races whichever task initiated the shutdown.
/// A writer that observes the closed queue must already find the initiating
/// reason recorded, otherwise its `WriterStopped` fallback would win the
/// first-reason latch.
#[test]
fn initiating_reason_is_recorded_before_the_writer_can_observe_closure() {
    for _ in 0..200 {
        let (tx, _rx) = oneshot::channel();
        let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
        let writer_sink = sink.clone();
        let writer = std::thread::spawn(move || {
            while !writer_sink.is_closed() {
                std::hint::spin_loop();
            }
            let seen = writer_sink.shutdown_reason();
            writer_sink.shutdown_with_reason(SessionEndReason::WriterStopped);
            seen
        });
        sink.shutdown_with_reason(SessionEndReason::SlowConsumer);
        assert_eq!(writer.join().unwrap(), Some(SessionEndReason::SlowConsumer));
        assert_eq!(sink.shutdown_reason(), Some(SessionEndReason::SlowConsumer));
    }
}

/// An `AsyncWrite` whose every write fails with a fixed error kind.
struct FailingWriter(ErrorKind);

impl AsyncWrite for FailingWriter {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Err(Error::from(self.0)))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_timed_out_socket_write_records_write_stalled() {
    let (sink, mut rx) = sink();
    let mut writer = FailingWriter(ErrorKind::TimedOut);
    assert!(sink.write_frame(&mut writer, "{}", "session").await.is_err());
    assert_eq!(sink.shutdown_reason(), Some(SessionEndReason::WriteStalled));
    assert!(sink.is_closed());
    assert!(rx.try_recv().is_ok());
}

#[tokio::test]
async fn a_broken_socket_write_records_write_failed() {
    let (sink, _rx) = sink();
    let mut writer = FailingWriter(ErrorKind::BrokenPipe);
    assert!(sink.write_frame(&mut writer, "{}", "session").await.is_err());
    assert_eq!(sink.shutdown_reason(), Some(SessionEndReason::WriteFailed));
}
