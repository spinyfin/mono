//! Registered callbacks driven by a consumer's scheduling state machine.

use std::future::Future;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::{Arc, Mutex};

use boss_engine_callback_registry::{CallbackOutcome, FixtureControl, InvocationRequest, RegistrationSpec};
use tokio::task::JoinHandle;

use crate::{LoopRunner, RegisteredLoop, fixture_scheduling, parked};

struct Input<E, O> {
    event: E,
    output: Mutex<Option<O>>,
}

/// The finite production pass registered by [`spawn_custom`]. Scheduling,
/// coalescing, retries and shutdown remain the consumer's responsibility.
pub struct CustomCallback<E, O> {
    control: FixtureControl,
    types: PhantomData<fn(E) -> O>,
}

impl<E, O> Clone for CustomCallback<E, O> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
            types: PhantomData,
        }
    }
}

impl<E, O> CustomCallback<E, O>
where
    E: Clone + Send + Sync + 'static,
    O: Send + 'static,
{
    /// Invoke one pass, preserving the scheduler's existing concurrency.
    /// A consumer that owns mutable state serializes access to that state.
    pub async fn invoke(&self, event: E) -> O {
        let input = Arc::new(Input {
            event,
            output: Mutex::new(None),
        });
        self.control
            .invoke_unserialized(InvocationRequest::event(input.clone()), None)
            .await;
        input
            .output
            .lock()
            .expect("callback output poisoned")
            .take()
            .expect("callback returned no output")
    }
}

/// Register a finite pass before handing its invoker to a custom scheduler.
/// The fixture driver calls the same pass with `fixture_event`; it never
/// starts the scheduler. Each runner restart rebuilds only the scheduler, so
/// consumers explicitly retain or reset their state as their protocol needs.
#[track_caller]
pub fn spawn_custom<R, E, O, H, HFut, L, LFut>(
    runner: R,
    spec: RegistrationSpec,
    fixture_event: E,
    handler: H,
    mut make_loop: L,
) -> JoinHandle<()>
where
    R: LoopRunner,
    E: Clone + Send + Sync + 'static,
    O: Send + 'static,
    H: Fn(E) -> HFut + Send + Sync + 'static,
    HFut: Future<Output = O> + Send + 'static,
    L: FnMut(CustomCallback<E, O>) -> LFut + Send + 'static,
    LFut: Future<Output = ()> + Send + 'static,
{
    let registry = boss_engine_callback_registry::current_registry().unwrap_or_default();
    let handler = Arc::new(handler);
    let registration = registry.register_fn(spec.with_source(Location::caller()), move |request| {
        let handler = handler.clone();
        let fixture_event = fixture_event.clone();
        async move {
            let input = request.payload::<Input<E, O>>();
            let event = input.map_or_else(
                || request.payload::<E>().cloned().unwrap_or(fixture_event),
                |input| input.event.clone(),
            );
            // Keep large consumer futures out of the registration adapter's
            // own future. Moving nested copies through the erased callback
            // can otherwise overflow a runtime worker's stack.
            let output = Box::pin(handler(event)).await;
            if let Some(input) = input {
                *input.output.lock().expect("callback output poisoned") = Some(output);
            }
            CallbackOutcome::completed()
        }
    });
    if fixture_scheduling() {
        return parked();
    }
    let callback = CustomCallback {
        control: registration.fixture_control(),
        types: PhantomData,
    };
    runner.run(RegisteredLoop::new(move || make_loop(callback.clone())))
}
