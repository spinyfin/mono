//! Behaviour of registered timers and subscribers, under paused time.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_engine_callback_loops::{
    Callback, FixedTimer, Subscriber, Supervised, TaskScope, spawn_adaptive, spawn_blocking, spawn_fixed,
    spawn_subscriber,
};
use boss_engine_callback_registry::{
    CallbackKind, CallbackOutcome, CallbackRegistry, FixtureDriver, StatementCoverage, current_registration_id,
    observe_statement,
};
use boss_event_bus::{Event, EventBus, EventKind, TopicFilter};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, MissedTickBehavior};

#[tokio::test]
async fn custom_fixture_invokes_the_real_pass_without_starting_its_scheduler() {
    use boss_engine_callback_loops::{RegistrationSpec, Schedule, spawn_custom};
    let registry = CallbackRegistry::for_fixtures();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let output = observed.clone();
    let handle = registry.sync_scope(|| {
        spawn_custom(
            TaskScope,
            RegistrationSpec::new(
                "custom_receive",
                CallbackKind::EventSubscriber,
                Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            "fixture".to_owned(),
            move |event| {
                let output = output.clone();
                async move {
                    assert!(current_registration_id().is_some());
                    output.lock().unwrap().push(event);
                }
            },
            |_callback| async {
                panic!("fixture scheduling must never start the receive loop");
            },
        )
    });
    let driver = FixtureDriver::new(registry.clone(), Arc::new(StatementCoverage::new()));
    for registration in registry.registrations() {
        driver.invoke(registration.id()).await.unwrap();
    }
    assert_eq!(*observed.lock().unwrap(), ["fixture"]);
    for registration in registry.registrations() {
        registration
            .fixture_control()
            .invoke_with(
                boss_engine_callback_registry::InvocationRequest::event(Arc::new("explicit".to_owned())),
                None,
            )
            .await;
    }
    assert_eq!(*observed.lock().unwrap(), ["fixture", "explicit"]);
    handle.abort();
}

#[tokio::test]
async fn custom_callbacks_preserve_concurrent_passes_and_typed_results() {
    use boss_engine_callback_loops::{RegistrationSpec, Schedule, spawn_custom};
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let handle = spawn_custom(
        TaskScope,
        RegistrationSpec::new(
            "concurrent_receive",
            CallbackKind::EventSubscriber,
            Schedule::EventDriven {
                initial_delay: Duration::ZERO,
            },
        ),
        0usize,
        move |event| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                event * 2
            }
        },
        |callback| async move {
            let (first, second) = tokio::join!(callback.invoke(2), callback.invoke(3));
            assert_eq!((first, second), (4, 6));
        },
    );
    tokio::time::timeout(secs(5), handle).await.unwrap().unwrap();
}

#[tokio::test]
async fn tokio_scheduler_keeps_the_catalog_for_nested_registrations() {
    use boss_engine_callback_loops::{RegistrationSpec, Schedule, Tokio, spawn_custom};
    let registry = CallbackRegistry::new();
    let handle = registry.sync_scope(|| {
        spawn_custom(
            Tokio,
            RegistrationSpec::new("parent", CallbackKind::BackgroundTask, Schedule::Manual),
            (),
            |()| async {},
            |_| async {
                let child = spawn_fixed(
                    Tokio,
                    Callback::named("nested_timer"),
                    FixedTimer::after_pass(secs(10)),
                    || async { CallbackOutcome::completed() },
                );
                child.abort();
            },
        )
    });
    handle.await.unwrap();
    let nested = registry
        .find_by_name("nested_timer")
        .pop()
        .expect("nested registration");
    let driver = FixtureDriver::new(registry, Arc::new(StatementCoverage::new()));
    assert!(driver.invoke(nested.id()).await.unwrap().outcome.is_success());
}

/// Seconds since the test started, one entry per pass.
#[derive(Clone)]
struct Passes {
    started: Instant,
    at: Arc<Mutex<Vec<u64>>>,
}

impl Passes {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            at: Arc::default(),
        }
    }

    fn record(&self) {
        self.at.lock().unwrap().push(self.started.elapsed().as_secs());
    }

    fn times(&self) -> Vec<u64> {
        self.at.lock().unwrap().clone()
    }

    /// A pass that records itself, then takes `takes` to finish.
    fn pass(&self, takes: Duration) -> impl FnMut() -> PassFuture + Send + 'static {
        let passes = self.clone();
        move || {
            let passes = passes.clone();
            Box::pin(async move {
                passes.record();
                tokio::time::sleep(takes).await;
                CallbackOutcome::completed()
            })
        }
    }
}

type PassFuture = std::pin::Pin<Box<dyn Future<Output = CallbackOutcome> + Send>>;

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// Sleep until `seconds` after the test started. Paused time advances through
/// every earlier timer on the way.
async fn run_until(passes: &Passes, seconds: u64) {
    tokio::time::sleep_until(passes.started + secs(seconds)).await;
}

fn status_event(execution_id: &str, status: &str) -> Event {
    Event::ExecutionStatusChanged {
        execution_id: execution_id.to_owned(),
        task_id: "task".to_owned(),
        status: status.to_owned(),
    }
}

fn status_of(event: Event) -> Option<String> {
    match event {
        Event::ExecutionStatusChanged { status, .. } => Some(status),
        _ => None,
    }
}

fn status_subscriber(bus: &Arc<EventBus>) -> Subscriber<String> {
    Subscriber {
        name: "status_events",
        bus: Arc::clone(bus),
        filter: TopicFilter::kind(EventKind::ExecutionStatusChanged),
        fixture_event: "fixture".to_owned(),
    }
}

/// Let every runnable task reach its next await.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

#[tokio::test(start_paused = true)]
async fn after_pass_cadence_counts_from_the_end_of_each_pass() {
    let passes = Passes::new();
    let handle = spawn_fixed(
        TaskScope,
        Callback::named("after_pass"),
        FixedTimer::after_pass(secs(10)),
        passes.pass(secs(5)),
    );
    run_until(&passes, 31).await;
    assert_eq!(passes.times(), [0, 15, 30]);
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn ticks_cadence_holds_the_interval_grid() {
    let passes = Passes::new();
    let handle = spawn_fixed(
        TaskScope,
        Callback::named("ticks"),
        FixedTimer::ticks(secs(10)),
        passes.pass(secs(5)),
    );
    run_until(&passes, 31).await;
    assert_eq!(passes.times(), [0, 10, 20, 30]);
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn missed_tick_behavior_decides_how_ticks_recover_from_a_slow_pass() {
    let default = FixedTimer::ticks(secs(10));
    let skip = default.clone().missed_tick_behavior(MissedTickBehavior::Skip);
    // The first pass overruns the ticks at 10, 20 and 30.
    for (timer, expected) in [(default, &[0, 35, 35, 35, 40, 50][..]), (skip, &[0, 35, 40, 50][..])] {
        let passes = Passes::new();
        let mut record = passes.pass(Duration::ZERO);
        let mut first = true;
        let handle = spawn_fixed(TaskScope, Callback::named("overrun"), timer, move || {
            let recorded = record();
            let takes = if std::mem::take(&mut first) {
                secs(35)
            } else {
                Duration::ZERO
            };
            async move {
                let outcome = recorded.await;
                tokio::time::sleep(takes).await;
                outcome
            }
        });
        run_until(&passes, 51).await;
        assert_eq!(passes.times(), expected);
        handle.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn initial_delay_holds_back_the_first_pass_in_both_cadences() {
    for timer in [FixedTimer::ticks(secs(10)), FixedTimer::after_pass(secs(10))] {
        let passes = Passes::new();
        let handle = spawn_fixed(
            TaskScope,
            Callback::named("delayed"),
            timer.initial_delay(secs(3)),
            passes.pass(Duration::ZERO),
        );
        run_until(&passes, 2).await;
        assert!(passes.times().is_empty());
        run_until(&passes, 24).await;
        assert_eq!(passes.times(), [3, 13, 23]);
        handle.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn adaptive_timer_follows_the_pass_interval_and_a_shorter_published_one() {
    let passes = Passes::new();
    let published = Arc::new(Mutex::new(None));
    let mut record = passes.pass(Duration::ZERO);
    let handle = spawn_adaptive(
        TaskScope,
        Callback::named("adaptive"),
        secs(5),
        move || {
            let recorded = record();
            async move { recorded.await.with_next_interval(secs(86_400)) }
        },
        {
            let published = Arc::clone(&published);
            move || {
                let interval = *published.lock().unwrap();
                async move { interval }
            }
        },
    );
    run_until(&passes, 100).await;
    assert_eq!(passes.times(), [5], "initial delay, then the pass's day-long interval");

    *published.lock().unwrap() = Some(secs(300));
    run_until(&passes, 304).await;
    assert_eq!(passes.times(), [5], "no pass before the shortened deadline");
    run_until(&passes, 306).await;
    assert_eq!(passes.times(), [5, 305], "deadline stays relative to the last pass");
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn aborting_the_handle_stops_plain_and_supervised_timers() {
    let plain = Passes::new();
    let supervised = Passes::new();
    let handles = [
        spawn_fixed(
            TaskScope,
            Callback::named("plain"),
            FixedTimer::ticks(secs(10)),
            plain.pass(Duration::ZERO),
        ),
        spawn_fixed(
            Supervised("supervised"),
            Callback::named("supervised"),
            FixedTimer::after_pass(secs(10)),
            supervised.pass(Duration::ZERO),
        ),
    ];
    run_until(&plain, 1).await;
    for handle in &handles {
        handle.abort();
    }
    run_until(&plain, 60).await;
    assert_eq!(plain.times(), [0]);
    assert_eq!(supervised.times(), [0]);
}

#[tokio::test(start_paused = true)]
async fn stop_condition_ends_the_loop_and_a_parked_timer_never_starts() {
    let passes = Passes::new();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = spawn_fixed(
        Supervised("stopping"),
        Callback::named("stopping"),
        FixedTimer::ticks(secs(10)).stop_when({
            let stop = Arc::clone(&stop);
            move || stop.load(Ordering::SeqCst)
        }),
        passes.pass(Duration::ZERO),
    );
    run_until(&passes, 11).await;
    stop.store(true, Ordering::SeqCst);
    handle.await.expect("the loop returns, which ends supervision");
    assert_eq!(passes.times(), [0, 10]);

    let registry = CallbackRegistry::new();
    let parked = Passes::new();
    let handle = registry.sync_scope(|| {
        spawn_fixed(
            TaskScope,
            Callback::named("parked"),
            FixedTimer::ticks(secs(10)).parked_if(true),
            parked.pass(Duration::ZERO),
        )
    });
    run_until(&parked, 30).await;
    assert!(parked.times().is_empty());
    assert_eq!(registry.registrations()[0].metadata().name, "parked");
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn fixture_scheduling_parks_every_loop_and_keeps_it_invokable() {
    let registry = CallbackRegistry::for_fixtures();
    let bus = Arc::new(EventBus::new());
    let fixed = Passes::new();
    let adaptive = Passes::new();
    let boots = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(Mutex::new(Vec::new()));

    let handles = registry.sync_scope(|| {
        [
            spawn_fixed(
                TaskScope,
                Callback::named("fixed"),
                FixedTimer::ticks(secs(1)),
                fixed.pass(Duration::ZERO),
            ),
            spawn_adaptive(
                TaskScope,
                Callback::named("adaptive"),
                Duration::ZERO,
                adaptive.pass(Duration::ZERO),
                || async { Some(secs(1)) },
            ),
            spawn_subscriber(
                Supervised("status_events"),
                status_subscriber(&bus),
                {
                    let boots = Arc::clone(&boots);
                    move || {
                        boots.fetch_add(1, Ordering::SeqCst);
                        async {}
                    }
                },
                status_of,
                {
                    let received = Arc::clone(&received);
                    move |status| {
                        received.lock().unwrap().push(status);
                        async {}
                    }
                },
            ),
        ]
    });
    assert_eq!(bus.subscriber_count(), 0, "a parked subscriber does not subscribe");
    bus.publish(status_event("execution", "live"));
    run_until(&fixed, 10).await;
    assert!(fixed.times().is_empty());
    assert!(adaptive.times().is_empty());
    assert_eq!(boots.load(Ordering::SeqCst), 0);
    assert!(received.lock().unwrap().is_empty());

    let kinds: Vec<_> = registry.registrations().iter().map(|r| r.metadata().kind).collect();
    assert_eq!(
        kinds,
        [CallbackKind::Sweep, CallbackKind::Sweep, CallbackKind::EventSubscriber]
    );
    let driver = FixtureDriver::new(registry.clone(), Arc::new(StatementCoverage::new()));
    driver.invoke_all().await;
    assert_eq!(fixed.times().len(), 1);
    assert_eq!(adaptive.times().len(), 1);
    assert_eq!(*received.lock().unwrap(), ["fixture"]);
    for handle in handles {
        handle.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn supervised_timer_restarts_after_a_panic_on_one_registration() {
    let registry = CallbackRegistry::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let handle = registry.sync_scope(|| {
        let attempts = Arc::clone(&attempts);
        spawn_fixed(
            Supervised("panicking_timer"),
            Callback::named("panicking_timer"),
            FixedTimer::after_pass(secs(10)),
            move || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert!(attempt > 0, "first pass panics");
                    CallbackOutcome::completed()
                }
            },
        )
    });
    tokio::time::sleep(secs(1)).await;
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "the restarted loop ran a pass at once"
    );
    assert_eq!(registry.len(), 1);
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn supervised_subscriber_reruns_its_boot_pass_and_resubscribes() {
    let bus = Arc::new(EventBus::new());
    let boots = Arc::new(AtomicUsize::new(0));
    let (seen, mut received) = mpsc::unbounded_channel();
    let handle = spawn_subscriber(
        Supervised("status_events"),
        status_subscriber(&bus),
        {
            let boots = Arc::clone(&boots);
            move || {
                boots.fetch_add(1, Ordering::SeqCst);
                async {}
            }
        },
        status_of,
        move |status: String| {
            let seen = seen.clone();
            async move {
                assert_ne!(status, "panic", "this event panics the handler");
                seen.send(status).unwrap();
            }
        },
    );
    bus.publish(status_event("a", "panic"));
    tokio::time::sleep(secs(1)).await;
    assert_eq!(boots.load(Ordering::SeqCst), 2);

    bus.publish(status_event("b", "after"));
    assert_eq!(received.recv().await.unwrap(), "after");
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn events_published_while_busy_coalesce_to_the_newest() {
    let bus = Arc::new(EventBus::new());
    let gate = Arc::new(Semaphore::new(0));
    let (seen, mut received) = mpsc::unbounded_channel();
    let handle = spawn_subscriber(
        TaskScope,
        status_subscriber(&bus),
        {
            let gate = Arc::clone(&gate);
            move || {
                let gate = Arc::clone(&gate);
                async move { gate.acquire().await.unwrap().forget() }
            }
        },
        status_of,
        move |status: String| {
            let seen = seen.clone();
            async move { seen.send(status).unwrap() }
        },
    );
    // Published while the boot pass is still running.
    for status in ["queued", "ready", "running"] {
        bus.publish(status_event("execution", status));
    }
    settle().await;
    assert!(received.try_recv().is_err(), "events wait for the boot pass");

    gate.add_permits(1);
    assert_eq!(received.recv().await.unwrap(), "running");
    settle().await;
    assert!(received.try_recv().is_err(), "superseded events are not delivered");
    handle.abort();
}

#[tokio::test(start_paused = true)]
async fn blocking_work_is_attributed_to_the_callback() {
    let registry = CallbackRegistry::new();
    let (seen, mut received) = mpsc::unbounded_channel();
    let handle = registry.sync_scope(|| {
        spawn_fixed(
            TaskScope,
            Callback::named("blocking"),
            FixedTimer::after_pass(secs(10)),
            move || {
                let seen = seen.clone();
                async move {
                    let id = spawn_blocking(|| {
                        observe_statement("SELECT blocking");
                        current_registration_id()
                    })
                    .await
                    .unwrap();
                    seen.send(id).unwrap();
                    CallbackOutcome::completed()
                }
            },
        )
    });
    let registration = Arc::clone(&registry.registrations()[0]);
    assert_eq!(received.recv().await.unwrap().as_ref(), Some(registration.id()));

    let driver = FixtureDriver::new(registry.clone(), Arc::new(StatementCoverage::new()));
    let completion = driver.invoke(registration.id()).await.unwrap();
    assert_eq!(completion.statement_count, 1);
    handle.abort();
}
