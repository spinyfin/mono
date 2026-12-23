use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_event_bus::{Event, EventBus};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::TimerWheel;
use crate::wake::{RECHECK, WakeSource, WallClock, spawn_wake_loop};

const WEEK: i64 = 7 * 24 * 3600;
const START: i64 = 1_800_000_000;

struct Store {
    pending: Mutex<Vec<i64>>,
    fired: mpsc::UnboundedSender<(i64, i64)>,
}

impl WakeSource for Store {
    fn next_due(&self) -> Option<i64> {
        self.pending.lock().unwrap().iter().copied().min()
    }

    fn fire_due(&self, now: i64) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.pending.lock().unwrap().retain(|due| {
                let fire = *due <= now;
                if fire {
                    self.fired.send((*due, now)).unwrap();
                }
                !fire
            });
        })
    }
}

/// A wall clock that follows tokio's (paused) time, plus `jump`, which stands
/// for time the monotonic clock did not see.
fn clock(jump: Arc<AtomicI64>) -> WallClock {
    let started = Instant::now();
    Arc::new(move || START + started.elapsed().as_secs() as i64 + jump.load(Ordering::SeqCst))
}

struct Fixture {
    bus: Arc<EventBus>,
    store: Arc<Store>,
    fired: mpsc::UnboundedReceiver<(i64, i64)>,
    jump: Arc<AtomicI64>,
}

fn start(pending: Vec<i64>) -> Fixture {
    let bus = Arc::new(EventBus::new());
    let (send, fired) = mpsc::unbounded_channel();
    let store = Arc::new(Store {
        pending: Mutex::new(pending),
        fired: send,
    });
    let jump = Arc::new(AtomicI64::new(0));
    let wheel = Arc::new(TimerWheel::spawn(Arc::clone(&bus)));
    spawn_wake_loop(wheel, &bus, "test_wake", store.clone(), clock(jump.clone()));
    Fixture {
        bus,
        store,
        fired,
        jump,
    }
}

async fn assert_no_more(fired: &mut mpsc::UnboundedReceiver<(i64, i64)>) {
    tokio::time::sleep(RECHECK * 10).await;
    assert!(fired.try_recv().is_err(), "a wake fired twice");
}

#[tokio::test(start_paused = true)]
async fn fires_at_the_wake_time_and_only_once() {
    let mut fixture = start(vec![START + 90]);

    let (due, at) = fixture.fired.recv().await.unwrap();

    assert_eq!(due, START + 90);
    assert!((START + 90..=START + 91).contains(&at), "fired at {at}");
    assert_no_more(&mut fixture.fired).await;
}

#[tokio::test(start_paused = true)]
async fn a_wake_that_passed_while_the_process_was_down_fires_at_start_up() {
    let started = Instant::now();
    let mut fixture = start(vec![START - WEEK]);

    let (due, _) = fixture.fired.recv().await.unwrap();

    assert_eq!(due, START - WEEK);
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_no_more(&mut fixture.fired).await;
}

#[tokio::test(start_paused = true)]
async fn a_wake_that_passed_during_sleep_fires_within_the_recheck_interval() {
    let mut fixture = start(vec![START + WEEK]);
    tokio::time::sleep(Duration::from_secs(1)).await;

    let woke = Instant::now();
    fixture.jump.store(WEEK + 3600, Ordering::SeqCst);
    fixture.fired.recv().await.unwrap();

    assert!(woke.elapsed() <= RECHECK, "took {:?}", woke.elapsed());
    assert_no_more(&mut fixture.fired).await;
}

#[tokio::test(start_paused = true)]
async fn a_work_item_change_picks_up_an_earlier_wake() {
    let mut fixture = start(vec![START + WEEK]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let changed = Instant::now();

    fixture.store.pending.lock().unwrap().push(START);
    fixture.bus.publish(Event::WorkItemChanged {
        product_id: "product".into(),
        task_id: "task".into(),
    });

    assert_eq!(fixture.fired.recv().await.unwrap().0, START);
    assert_eq!(changed.elapsed(), Duration::ZERO);
}
