use std::collections::HashMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::time::{Duration, Instant};

use boss_event_bus::{Event, EventBus};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::time::DelayQueue;

/// Longest wait the loop will queue. `DelayQueue` panics on deadlines more than
/// 2^36 ms (about 795 days) past its elapsed time, and callers pass through
/// times parsed from provider messages.
const MAX_DELAY: Duration = Duration::from_secs(365 * 24 * 60 * 60);

enum Command {
    Schedule(String, Instant),
    Cancel(String),
}

/// A shared timer-wheel: schedule deadlines by id, get an
/// `Event::Timer { deadline_id }` published onto the bus when each one
/// elapses.
///
/// Scheduling an id that is already pending replaces its deadline (the
/// earlier one is discarded without firing); [`cancel`](Self::cancel)
/// removes it entirely. The background loop is aborted when the
/// `TimerWheel` is dropped.
pub struct TimerWheel {
    commands: mpsc::UnboundedSender<Command>,
    loop_handle: JoinHandle<()>,
}

impl TimerWheel {
    /// Spawn the background loop that drives deadline delivery, publishing
    /// onto `bus` as deadlines elapse.
    pub fn spawn(bus: Arc<EventBus>) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let loop_handle = boss_task_scope::spawn(run_loop(receiver, bus));
        Self { commands, loop_handle }
    }

    /// Schedule (or reschedule) `deadline_id` to fire at `deadline`. A deadline
    /// more than 365 days out is brought forward to 365 days from now.
    pub fn schedule_at(&self, deadline_id: impl Into<String>, deadline: Instant) {
        let _ = self.commands.send(Command::Schedule(deadline_id.into(), deadline));
    }

    /// Schedule (or reschedule) `deadline_id` to fire `delay` from now, by the
    /// clock the loop sleeps on. That is tokio's, which tests can pause: a
    /// repeating deadline read off the system clock would fall behind it and
    /// fire at once, forever.
    pub fn schedule_after(&self, deadline_id: impl Into<String>, delay: Duration) {
        self.schedule_at(deadline_id, tokio::time::Instant::now().into_std() + delay);
    }

    /// Cancel a pending deadline. A no-op if `deadline_id` isn't currently
    /// scheduled (already fired, already cancelled, or never scheduled).
    pub fn cancel(&self, deadline_id: &str) {
        let _ = self.commands.send(Command::Cancel(deadline_id.to_owned()));
    }
}

impl Drop for TimerWheel {
    fn drop(&mut self) {
        self.loop_handle.abort();
    }
}

async fn run_loop(mut commands: mpsc::UnboundedReceiver<Command>, bus: Arc<EventBus>) {
    let mut deadlines = DelayQueue::new();
    let mut keys = HashMap::new();
    loop {
        tokio::select! {
            // Apply queued cancellations and reschedules before expiring timers.
            biased;
            command = commands.recv() => match command {
                Some(Command::Schedule(id, deadline)) => {
                    let deadline = tokio::time::Instant::from_std(deadline)
                        .min(tokio::time::Instant::now() + MAX_DELAY);
                    if let Some(key) = keys.get(&id) {
                        deadlines.reset_at(key, deadline);
                    } else {
                        let key = deadlines.insert_at(id.clone(), deadline);
                        keys.insert(id, key);
                    }
                }
                Some(Command::Cancel(id)) => {
                    if let Some(key) = keys.remove(&id) {
                        deadlines.remove(&key);
                    }
                }
                None => return,
            },
            Some(expired) = poll_fn(|cx| deadlines.poll_expired(cx)), if !deadlines.is_empty() => {
                let id = expired.into_inner();
                keys.remove(&id);
                bus.publish(Event::Timer { deadline_id: id });
            }
        }
    }
}
