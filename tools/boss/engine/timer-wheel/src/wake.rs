//! Persisted wake-ups on the timer wheel.
//!
//! The wheel holds deadlines in memory, against a monotonic clock that stands
//! still while the machine sleeps. A wake that must survive a restart or a
//! closed laptop lid is stored by its owner as a wall-clock time and driven
//! from here: the loop asks the store for its earliest due time, never sleeps
//! longer than [`RECHECK`] on it, and compares against the wall clock each
//! time it looks.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_engine_callback_loops as callbacks;
use boss_event_bus::{Event, EventBus, EventKind, Subscription, TopicFilter};
use tokio::task::JoinHandle;

use crate::TimerWheel;

/// The longest the loop goes without re-reading the wall clock, and so the
/// longest a wake can be late after the machine resumes from sleep.
pub const RECHECK: Duration = Duration::from_secs(30);

/// A durable set of wall-clock wake-ups.
pub trait WakeSource: Send + Sync + 'static {
    /// The earliest pending wake, in epoch seconds.
    fn next_due(&self) -> Option<i64>;

    /// Act on every wake due at or before `now`. The source must claim each
    /// wake in its store, so that a second call does not repeat it.
    fn fire_due(&self, now: i64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// The wall clock in epoch seconds.
pub type WallClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The system wall clock.
pub fn system_clock() -> WallClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX))
    })
}

/// Drive `source` on `wheel` until `bus` closes.
///
/// The first pass runs at once, so wakes that came due while the process was
/// down fire at start-up. Afterwards a pass runs when the next wake is due,
/// when a work item changes (the store may hold an earlier time now), and at
/// least every [`RECHECK`]. `deadline_id` names this source on the wheel.
pub fn spawn_wake_loop(
    wheel: Arc<TimerWheel>,
    bus: &EventBus,
    deadline_id: &'static str,
    source: Arc<dyn WakeSource>,
    clock: WallClock,
) -> JoinHandle<()> {
    // Subscribe before returning so an immediate change is not lost.
    let events = bus.subscribe(TopicFilter::kinds([EventKind::Timer, EventKind::WorkItemChanged]));
    callbacks::spawn_custom(
        callbacks::TaskScope,
        callbacks::RegistrationSpec::new(
            deadline_id,
            callbacks::CallbackKind::EventSubscriber,
            callbacks::Schedule::EventDriven {
                initial_delay: Duration::ZERO,
            },
        ),
        (),
        move |()| {
            let source = source.clone();
            let clock = clock.clone();
            let wheel = wheel.clone();
            async move {
                let now = clock();
                if source.next_due().is_some_and(|due| due <= now) {
                    source.fire_due(now).await;
                }
                let now = clock();
                let nap = source
                    .next_due()
                    .filter(|due| *due > now)
                    .map_or(RECHECK, |due| Duration::from_secs(due.abs_diff(now)).min(RECHECK));
                wheel.schedule_after(deadline_id, nap);
                nap
            }
        },
        {
            let mut events = Some(events);
            move |callback| run(callback, events.take().expect("wake loop runs once"), deadline_id)
        },
    )
}

async fn run(callback: callbacks::CustomCallback<(), Duration>, mut events: Subscription, deadline_id: &str) {
    loop {
        let nap = callback.invoke(()).await;
        // Bus delivery is best-effort, so a dropped timer event must not stall
        // the loop.
        let backstop = tokio::time::sleep(nap + RECHECK);
        tokio::pin!(backstop);
        loop {
            tokio::select! {
                () = &mut backstop => break,
                event = events.recv() => match event {
                    Some(Event::Timer { deadline_id: fired }) if fired != deadline_id => {}
                    Some(_) => break,
                    None => return,
                },
            }
        }
    }
}
