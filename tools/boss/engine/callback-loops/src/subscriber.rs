//! Registered event subscribers.

use std::future::Future;
use std::sync::Arc;

use boss_engine_callback_registry::register_event_subscriber;
use boss_event_bus::{Event, EventBus, TopicFilter};
use tokio::task::JoinHandle;

use crate::{LoopRunner, RegisteredLoop, fixture_scheduling, parked};

/// What an event subscriber registers itself as and listens to.
pub struct Subscriber<E> {
    /// Registration name.
    pub name: &'static str,
    pub bus: Arc<EventBus>,
    pub filter: TopicFilter,
    /// What a fixture driver hands the handler in place of a bus event.
    pub fixture_event: E,
}

/// Register an event subscriber and start its receive loop on `runner`.
///
/// Each run of the loop subscribes, awaits `boot` (the full reconcile that
/// covers events the bus cannot replay), then hands every event `decode`
/// accepts to `handler`, one at a time. Events published during the boot pass
/// wait in the mailbox, and the first run's subscription exists by the time
/// this function returns. Only `handler` is the registered callback.
#[track_caller]
pub fn spawn_subscriber<R, E, B, BFut, D, H, HFut>(
    runner: R,
    subscriber: Subscriber<E>,
    boot: B,
    decode: D,
    handler: H,
) -> JoinHandle<()>
where
    R: LoopRunner,
    E: Clone + Send + Sync + 'static,
    B: FnMut() -> BFut + Send + 'static,
    BFut: Future<Output = ()> + Send + 'static,
    D: Fn(Event) -> Option<E> + Send + Sync + 'static,
    H: Fn(E) -> HFut + Send + Sync + 'static,
    HFut: Future<Output = ()> + Send + 'static,
{
    let Subscriber {
        name,
        bus,
        filter,
        fixture_event,
    } = subscriber;
    // With no registry installed, the adapter goes into a private catalog that
    // is dropped on return, which leaves it a standalone control.
    let registry = boss_engine_callback_registry::current_registry().unwrap_or_default();
    let adapter = register_event_subscriber(&registry, name, Some(fixture_event), handler);
    if fixture_scheduling() {
        return parked();
    }
    let mut first = Some(bus.subscribe(filter.clone()));
    let boot = Arc::new(tokio::sync::Mutex::new(boot));
    let decode = Arc::new(decode);
    runner.run(RegisteredLoop::new(move || {
        let mut subscription = first.take().unwrap_or_else(|| bus.subscribe(filter.clone()));
        let adapter = adapter.clone();
        let boot = Arc::clone(&boot);
        let decode = Arc::clone(&decode);
        async move {
            {
                let mut boot = boot.lock().await;
                boot().await;
            }
            while let Some(event) = subscription.recv().await {
                if let Some(event) = decode(event) {
                    adapter.dispatch(event).await;
                }
            }
        }
    }))
}
