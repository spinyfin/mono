use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use crate::registry::{
    CallbackCompletion, CallbackKind, CallbackOutcome, CallbackRegistry, FixtureControl, InvocationRequest,
    RegisteredCallback, RegistrationSpec, Schedule,
};

/// Register an event-subscriber callback with a production invoker.
///
/// `fixture_event` is what the deterministic driver supplies when it invokes
/// the registration without a real event. Returning `None` makes the adapter a
/// production-only registration; the driver will record a zero-statement
/// completion for it.
pub fn register_event_subscriber<E, F, Fut>(
    registry: &CallbackRegistry,
    name: impl Into<String>,
    fixture_event: Option<E>,
    handler: F,
) -> EventSubscriberAdapter<E>
where
    E: Clone + Send + Sync + 'static,
    F: Fn(E) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    EventSubscriberAdapter::register(registry, name, fixture_event, handler)
}

/// Register an RPC-handler callback with a production invoker.
pub fn register_rpc_handler<Req, F, Fut>(
    registry: &CallbackRegistry,
    name: impl Into<String>,
    fixture_request: Option<Req>,
    handler: F,
) -> RpcHandlerAdapter<Req>
where
    Req: Clone + Send + Sync + 'static,
    F: Fn(Req) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    RpcHandlerAdapter::register(registry, name, fixture_request, handler)
}

/// Typed event-subscriber adapter. The production loop calls [`dispatch`];
/// the fixture driver calls the same registered callback with the fixture
/// event.
///
/// [`dispatch`]: Self::dispatch
pub struct EventSubscriberAdapter<E> {
    registration: Arc<RegisteredCallback>,
    _event: PhantomData<fn(E)>,
}

impl<E> Clone for EventSubscriberAdapter<E> {
    fn clone(&self) -> Self {
        Self {
            registration: Arc::clone(&self.registration),
            _event: PhantomData,
        }
    }
}

impl<E> EventSubscriberAdapter<E>
where
    E: Clone + Send + Sync + 'static,
{
    pub fn register<F, Fut>(
        registry: &CallbackRegistry,
        name: impl Into<String>,
        fixture_event: Option<E>,
        handler: F,
    ) -> Self
    where
        F: Fn(E) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let fixture_event = fixture_event.map(Arc::new);
        let callback = {
            let handler = Arc::clone(&handler);
            let fixture_event = fixture_event.clone();
            move |request: InvocationRequest| {
                let handler = Arc::clone(&handler);
                let fixture_event = fixture_event.clone();
                async move {
                    let event = request
                        .payload::<E>()
                        .cloned()
                        .or_else(|| fixture_event.as_deref().cloned());
                    match event {
                        Some(event) => {
                            handler(event).await;
                            CallbackOutcome::active()
                        }
                        None => CallbackOutcome::skipped("event subscriber has no fixture event"),
                    }
                }
            }
        };
        let registration = registry.register_fn(
            RegistrationSpec::new(
                name,
                CallbackKind::EventSubscriber,
                Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            callback,
        );
        Self {
            registration,
            _event: PhantomData,
        }
    }

    pub fn registration(&self) -> &Arc<RegisteredCallback> {
        &self.registration
    }

    pub fn fixture_control(&self) -> FixtureControl {
        self.registration.fixture_control()
    }

    /// Production entry point: run the same callback used by the fixture
    /// driver, now with the real event payload.
    pub async fn dispatch(&self, event: E) -> CallbackCompletion {
        self.registration
            .fixture_control()
            .invoke_with(InvocationRequest::event(Arc::new(event)), None)
            .await
    }
}

/// Typed RPC-handler adapter. The dispatch path calls [`dispatch`]; the
/// fixture driver uses the stored fixture request.
///
/// [`dispatch`]: Self::dispatch
pub struct RpcHandlerAdapter<Req> {
    registration: Arc<RegisteredCallback>,
    _request: PhantomData<fn(Req)>,
}

impl<Req> Clone for RpcHandlerAdapter<Req> {
    fn clone(&self) -> Self {
        Self {
            registration: Arc::clone(&self.registration),
            _request: PhantomData,
        }
    }
}

impl<Req> RpcHandlerAdapter<Req>
where
    Req: Clone + Send + Sync + 'static,
{
    pub fn register<F, Fut>(
        registry: &CallbackRegistry,
        name: impl Into<String>,
        fixture_request: Option<Req>,
        handler: F,
    ) -> Self
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let fixture_request = fixture_request.map(Arc::new);
        let callback = {
            let handler = Arc::clone(&handler);
            let fixture_request = fixture_request.clone();
            move |request: InvocationRequest| {
                let handler = Arc::clone(&handler);
                let fixture_request = fixture_request.clone();
                async move {
                    let request = request
                        .payload::<Req>()
                        .cloned()
                        .or_else(|| fixture_request.as_deref().cloned());
                    match request {
                        Some(request) => {
                            handler(request).await;
                            CallbackOutcome::active()
                        }
                        None => CallbackOutcome::skipped("RPC handler has no fixture request"),
                    }
                }
            }
        };
        let registration = registry.register_fn(
            RegistrationSpec::new(name, CallbackKind::RpcHandler, Schedule::Manual),
            callback,
        );
        Self {
            registration,
            _request: PhantomData,
        }
    }

    pub fn registration(&self) -> &Arc<RegisteredCallback> {
        &self.registration
    }

    pub fn fixture_control(&self) -> FixtureControl {
        self.registration.fixture_control()
    }

    /// Production entry point: run the same callback used by the fixture
    /// driver, now with the real request.
    ///
    /// Unlike the fixture path, concurrent production requests are not
    /// serialized: each dispatch runs with normal RPC concurrency.
    pub async fn dispatch(&self, request: Req) -> CallbackCompletion {
        self.registration
            .fixture_control()
            .invoke_unserialized(InvocationRequest::rpc(Arc::new(request)), None)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CallbackObserver, observe_statement};
    use crate::coverage::StatementCoverage;

    #[tokio::test]
    async fn event_adapter_uses_fixture_event_without_a_second_registration() {
        let registry = CallbackRegistry::new();
        let coverage = Arc::new(StatementCoverage::new());
        let adapter = register_event_subscriber(
            &registry,
            "test_event",
            Some("fixture".to_owned()),
            |event| async move {
                if event == "fixture" {
                    observe_statement("SELECT event");
                } else {
                    assert_eq!(event, "live");
                }
            },
        );

        assert_eq!(registry.len(), 1);
        assert_eq!(adapter.registration().metadata().name, "test_event");
        let driver = crate::FixtureDriver::new(registry.clone(), coverage.clone());
        let completions = driver.invoke_all().await;
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].statement_count, 1);
        coverage.ensure_all_contributed(&registry).unwrap();

        let completion = adapter.dispatch("live".to_owned()).await;
        assert_eq!(completion.trigger, crate::InvocationTrigger::Event);
    }

    #[tokio::test]
    async fn rpc_adapter_uses_fixture_request() {
        let registry = CallbackRegistry::new();
        let coverage = Arc::new(StatementCoverage::new());
        let adapter = register_rpc_handler(&registry, "test_rpc", Some(7u32), |request| async move {
            assert_eq!(request, 7);
            observe_statement("SELECT rpc");
        });
        assert_eq!(adapter.registration().metadata().kind, CallbackKind::RpcHandler);
        let driver = crate::FixtureDriver::new(registry.clone(), coverage.clone());
        driver.invoke_all().await;
        coverage.ensure_all_contributed(&registry).unwrap();
    }

    #[tokio::test]
    async fn rpc_production_dispatches_are_not_serialized() {
        let registry = CallbackRegistry::new();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let adapter = register_rpc_handler(&registry, "concurrent_rpc", Some(1u32), {
            let barrier = Arc::clone(&barrier);
            move |_request| {
                let barrier = Arc::clone(&barrier);
                async move {
                    barrier.wait().await;
                }
            }
        });

        let both = async {
            tokio::join!(adapter.dispatch(1), adapter.dispatch(2));
        };
        tokio::time::timeout(std::time::Duration::from_secs(1), both)
            .await
            .expect("one RPC dispatch must not block another behind the fixture serial lock");
    }

    #[test]
    fn callback_observer_trait_is_object_safe() {
        let _: Arc<dyn CallbackObserver> = Arc::new(StatementCoverage::new());
    }
}
