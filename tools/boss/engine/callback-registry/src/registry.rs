use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::panic::Location;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::context::{self, CallbackContext, CallbackObserver, InvocationContext};

/// Future returned by an invokable callback.
pub type CallbackFuture = Pin<Box<dyn Future<Output = CallbackOutcome> + Send + 'static>>;

pub type CallbackFn = dyn Fn(InvocationRequest) -> CallbackFuture + Send + Sync + 'static;

/// Stable identifier for a registration.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct RegistrationId(String);

impl RegistrationId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RegistrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for RegistrationId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for RegistrationId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// What kind of production callback a registration represents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallbackKind {
    Sweep,
    EventSubscriber,
    RpcHandler,
    BackgroundTask,
    Other,
}

impl CallbackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sweep => "sweep",
            Self::EventSubscriber => "event_subscriber",
            Self::RpcHandler => "rpc_handler",
            Self::BackgroundTask => "background_task",
            Self::Other => "other",
        }
    }
}

/// Whether registered sweeps start their production boot pass and timer.
///
/// Choose this on the registry before production registrations start. Fixture
/// mode keeps the same invokable catalog and leaves Automatic scheduling as
/// the production default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SchedulingMode {
    /// Fire immediately on spawn, then on the callback's timer.
    #[default]
    Automatic,
    /// Register the callback and do not start boot or timer invocations.
    Fixture,
}

/// How the production callback is normally triggered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Schedule {
    /// No timer. The callback runs only when explicitly invoked.
    Manual,
    /// Runs immediately on spawn, then once per interval.
    Fixed {
        interval: Duration,
        initial_delay: Duration,
    },
    /// Runs immediately on spawn; each pass supplies the next interval.
    Adaptive {
        initial_delay: Duration,
        cadence_poll_interval: Duration,
    },
    /// Runs when a matching event arrives.
    EventDriven { initial_delay: Duration },
}

impl Schedule {
    pub fn fixed(interval: Duration) -> Self {
        Self::Fixed {
            interval,
            initial_delay: Duration::ZERO,
        }
    }

    pub fn adaptive() -> Self {
        Self::Adaptive {
            initial_delay: Duration::ZERO,
            cadence_poll_interval: Duration::from_secs(60),
        }
    }

    pub fn interval(&self) -> Option<Duration> {
        match self {
            Self::Fixed { interval, .. } => Some(*interval),
            _ => None,
        }
    }

    pub fn initial_delay(&self) -> Duration {
        match self {
            Self::Manual => Duration::ZERO,
            Self::Fixed { initial_delay, .. }
            | Self::Adaptive { initial_delay, .. }
            | Self::EventDriven { initial_delay } => *initial_delay,
        }
    }
}

/// Metadata the registration catalog exposes for one callback.
#[derive(Clone, Debug)]
pub struct RegistrationMetadata {
    pub id: RegistrationId,
    pub name: String,
    pub kind: CallbackKind,
    pub schedule: Schedule,
    pub source: Option<&'static Location<'static>>,
}

/// Caller-supplied description used to create a [`RegisteredCallback`].
#[derive(Clone, Debug)]
pub struct RegistrationSpec {
    pub id: RegistrationId,
    pub name: String,
    pub kind: CallbackKind,
    pub schedule: Schedule,
    pub source: Option<&'static Location<'static>>,
}

impl RegistrationSpec {
    pub fn new(name: impl Into<String>, kind: CallbackKind, schedule: Schedule) -> Self {
        let name = name.into();
        Self {
            id: RegistrationId::new(name.clone()),
            name,
            kind,
            schedule,
            source: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<RegistrationId>) -> Self {
        self.id = id.into();
        self
    }

    pub fn with_source(mut self, source: &'static Location<'static>) -> Self {
        self.source = Some(source);
        self
    }

    /// Build the conventional registration for a callback defined at
    /// `caller`. Thin wiring can override the name with
    /// [`with_registration_name`].
    pub fn for_caller(caller: &'static Location<'static>, kind: CallbackKind, schedule: Schedule) -> Self {
        if let Some(name) = preferred_registration_name() {
            return Self::new(name, kind, schedule).with_source(caller);
        }
        let file = caller.file();
        let module = file
            .rsplit('/')
            .next()
            .unwrap_or(file)
            .strip_suffix(".rs")
            .unwrap_or(file);
        let id = format!("{file}:{}:{}", caller.line(), caller.column());
        Self::new(module, kind, schedule).with_id(id).with_source(caller)
    }
}

/// What happened during one callback invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CallbackOutcome {
    /// Whether the callback did work worth logging.
    pub activity: bool,
    /// Adaptive loops return the next delay from each pass.
    pub next_interval: Option<Duration>,
    /// A callback that caught its own failure can report it here.
    pub error: Option<String>,
}

impl CallbackOutcome {
    pub fn completed() -> Self {
        Self::default()
    }

    pub fn active() -> Self {
        Self {
            activity: true,
            ..Self::default()
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            error: Some(reason.into()),
            ..Self::default()
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    pub fn with_next_interval(mut self, interval: Duration) -> Self {
        self.next_interval = Some(interval);
        self
    }

    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }
}

/// Completion record delivered to observers after an invocation.
#[derive(Clone, Debug)]
pub struct CallbackCompletion {
    pub registration_id: RegistrationId,
    pub outcome: CallbackOutcome,
    pub statement_count: usize,
    pub elapsed: Duration,
    pub trigger: InvocationTrigger,
}

/// What asked a callback to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvocationTrigger {
    Scheduled,
    Fixture,
    Event,
    Rpc,
}

/// Input to an invokable callback.
#[derive(Clone)]
pub struct InvocationRequest {
    pub trigger: InvocationTrigger,
    payload: Option<Arc<dyn Any + Send + Sync>>,
}

impl InvocationRequest {
    pub fn scheduled() -> Self {
        Self {
            trigger: InvocationTrigger::Scheduled,
            payload: None,
        }
    }

    pub fn fixture() -> Self {
        Self {
            trigger: InvocationTrigger::Fixture,
            payload: None,
        }
    }

    pub fn event(payload: Arc<dyn Any + Send + Sync>) -> Self {
        Self {
            trigger: InvocationTrigger::Event,
            payload: Some(payload),
        }
    }

    pub fn rpc(payload: Arc<dyn Any + Send + Sync>) -> Self {
        Self {
            trigger: InvocationTrigger::Rpc,
            payload: Some(payload),
        }
    }

    pub fn payload<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.payload.as_ref()?.downcast_ref::<T>()
    }
}

struct FixtureControlInner {
    metadata: Arc<RegistrationMetadata>,
    callback: Arc<CallbackFn>,
    registry: Option<Weak<RegistryInner>>,
    serial: tokio::sync::Mutex<()>,
}

/// A callback's invokable control surface.
///
/// Production timer loops hold the same control the fixture driver uses, so
/// manual fixture invocation and a scheduled pass cannot overlap for the same
/// registration.
#[derive(Clone)]
pub struct FixtureControl {
    inner: Arc<FixtureControlInner>,
}

impl FixtureControl {
    fn new(
        metadata: Arc<RegistrationMetadata>,
        callback: Arc<CallbackFn>,
        registry: Option<Weak<RegistryInner>>,
    ) -> Self {
        Self {
            inner: Arc::new(FixtureControlInner {
                metadata,
                callback,
                registry,
                serial: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// A control for a callback that is not in a registry (for example a
    /// standalone subsystem test). The callback itself is still invokable.
    pub fn standalone(spec: RegistrationSpec, callback: Arc<CallbackFn>) -> Self {
        let metadata = Arc::new(RegistrationMetadata {
            id: spec.id,
            name: spec.name,
            kind: spec.kind,
            schedule: spec.schedule,
            source: spec.source,
        });
        Self::new(metadata, callback, None)
    }

    pub fn metadata(&self) -> &RegistrationMetadata {
        &self.inner.metadata
    }

    pub fn registration_id(&self) -> &RegistrationId {
        &self.inner.metadata.id
    }

    /// Invoke this callback with a fixture trigger and the supplied observer.
    pub async fn invoke(&self, observer: Arc<dyn CallbackObserver>) -> CallbackCompletion {
        self.invoke_with(InvocationRequest::fixture(), Some(observer)).await
    }

    /// Invoke this callback with an explicit request and optional observer.
    ///
    /// Scheduled and fixture invocations share a per-registration serial
    /// lock, so a manual fixture pass cannot overlap a timer pass.
    pub async fn invoke_with(
        &self,
        request: InvocationRequest,
        observer: Option<Arc<dyn CallbackObserver>>,
    ) -> CallbackCompletion {
        self.invoke_inner(request, observer, true).await
    }

    /// Invoke without the per-registration serial lock.
    ///
    /// Production RPC dispatch uses this so concurrent requests for one
    /// handler keep their normal concurrency; the fixture driver still uses
    /// the serialized path.
    pub async fn invoke_unserialized(
        &self,
        request: InvocationRequest,
        observer: Option<Arc<dyn CallbackObserver>>,
    ) -> CallbackCompletion {
        self.invoke_inner(request, observer, false).await
    }

    async fn invoke_inner(
        &self,
        request: InvocationRequest,
        observer: Option<Arc<dyn CallbackObserver>>,
        serialize: bool,
    ) -> CallbackCompletion {
        let _serial = match serialize {
            true => Some(self.inner.serial.lock().await),
            false => None,
        };
        let trigger = request.trigger;
        let metadata = Arc::clone(&self.inner.metadata);
        let registry = self
            .inner
            .registry
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|inner| CallbackRegistry { inner });
        let invocation = InvocationContext::new(Arc::clone(&metadata), observer.clone(), registry);
        if let Some(observer) = &observer {
            observer.on_invocation_started(&metadata.id);
        }
        let callback = Arc::clone(&self.inner.callback);
        let outcome = invocation.clone().scope(async move { callback(request).await }).await;
        let completion = context::completion(
            &metadata,
            outcome,
            invocation.statement_count(),
            invocation.elapsed(),
            trigger,
        );
        if let Some(observer) = &observer {
            observer.on_completion(&completion);
        }
        completion
    }
}

#[derive(Default)]
struct RegistryInner {
    state: Mutex<RegistryState>,
    catalog_complete: tokio::sync::Notify,
    catalog_complete_flag: AtomicBool,
}

#[derive(Default)]
struct RegistryState {
    registrations: Vec<Arc<RegisteredCallback>>,
    used_ids: HashSet<String>,
    scheduling_mode: SchedulingMode,
}

/// Catalog of production callback registrations.
#[derive(Clone, Default)]
pub struct CallbackRegistry {
    inner: Arc<RegistryInner>,
}

impl CallbackRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A catalog that registers callbacks without starting boot or timer passes.
    pub fn for_fixtures() -> Self {
        let registry = Self::new();
        registry.set_scheduling_mode(SchedulingMode::Fixture);
        registry
    }

    /// Set whether scaffolded sweeps start their production boot pass and timer.
    ///
    /// Call this before those registrations start. Already-running loops keep
    /// the mode they observed at spawn.
    pub fn set_scheduling_mode(&self, mode: SchedulingMode) {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scheduling_mode = mode;
    }

    pub fn scheduling_mode(&self) -> SchedulingMode {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scheduling_mode
    }

    /// Signal that production wiring has finished registering callbacks.
    ///
    /// Serve calls this after every sweep, timer, event subscriber, hook and
    /// RPC route is in the catalog, before the accept loop. Fixture drivers
    /// wait on [`wait_until_catalog_complete`](Self::wait_until_catalog_complete)
    /// instead of polling for selected names.
    pub fn mark_catalog_complete(&self) {
        self.inner.catalog_complete_flag.store(true, Ordering::SeqCst);
        self.inner.catalog_complete.notify_waiters();
    }

    pub fn catalog_is_complete(&self) -> bool {
        self.inner.catalog_complete_flag.load(Ordering::SeqCst)
    }

    /// Wait until [`mark_catalog_complete`](Self::mark_catalog_complete).
    /// Returns immediately if the catalog is already complete.
    pub async fn wait_until_catalog_complete(&self) {
        if self.catalog_is_complete() {
            return;
        }
        let notified = self.inner.catalog_complete.notified();
        if self.catalog_is_complete() {
            return;
        }
        notified.await;
    }

    /// Register a callback and return the exact registration stored in the
    /// catalog. There is no second inventory: this list is the source of truth.
    pub fn register_fn<F, Fut>(&self, spec: RegistrationSpec, callback: F) -> Arc<RegisteredCallback>
    where
        F: Fn(InvocationRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CallbackOutcome> + Send + 'static,
    {
        let callback: Arc<CallbackFn> = Arc::new(move |request| Box::pin(callback(request)));
        self.register_callback(spec, callback)
    }

    /// Register a callback that is already type-erased.
    pub fn register_callback(&self, spec: RegistrationSpec, callback: Arc<CallbackFn>) -> Arc<RegisteredCallback> {
        let mut state = self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut id = spec.id.clone();
        if state.used_ids.contains(id.as_str()) {
            let base = id.as_str().to_owned();
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base}#{suffix}");
                if !state.used_ids.contains(&candidate) {
                    id = RegistrationId::new(candidate);
                    break;
                }
                suffix += 1;
            }
        }
        state.used_ids.insert(id.as_str().to_owned());
        let metadata = Arc::new(RegistrationMetadata {
            id: id.clone(),
            name: spec.name,
            kind: spec.kind,
            schedule: spec.schedule,
            source: spec.source,
        });
        let control = FixtureControl::new(metadata, callback, Some(Arc::downgrade(&self.inner)));
        let registration = Arc::new(RegisteredCallback { control });
        state.registrations.push(Arc::clone(&registration));
        drop(state);
        registration
    }

    /// Enumerate registrations in production registration order.
    pub fn registrations(&self) -> Vec<Arc<RegisteredCallback>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .registrations
            .clone()
    }

    pub fn len(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .registrations
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, id: &RegistrationId) -> Option<Arc<RegisteredCallback>> {
        self.registrations()
            .into_iter()
            .find(|registration| registration.id() == id)
    }

    pub fn find_by_name(&self, name: &str) -> Vec<Arc<RegisteredCallback>> {
        self.registrations()
            .into_iter()
            .filter(|registration| registration.metadata().name == name)
            .collect()
    }

    /// Install this registry on the current async task.
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        CallbackContext {
            registry: Some(self),
            invocation: None,
        }
        .scope(future)
        .await
    }

    /// Install this registry while synchronous registration code runs.
    pub fn sync_scope<R>(&self, work: impl FnOnce() -> R) -> R {
        CallbackContext {
            registry: Some(self.clone()),
            invocation: None,
        }
        .sync_scope(work)
    }
}

/// A registration as stored in a [`CallbackRegistry`].
pub struct RegisteredCallback {
    control: FixtureControl,
}

impl RegisteredCallback {
    pub fn metadata(&self) -> &RegistrationMetadata {
        self.control.metadata()
    }

    pub fn id(&self) -> &RegistrationId {
        self.control.registration_id()
    }

    pub fn fixture_control(&self) -> FixtureControl {
        self.control.clone()
    }

    /// Invoke this production callback directly.
    pub async fn invoke(&self, observer: Arc<dyn CallbackObserver>) -> CallbackCompletion {
        self.control.invoke(observer).await
    }

    /// Production RPC entry: the same callback the fixture driver invokes,
    /// without the per-registration serial lock.
    pub async fn invoke_rpc(&self, payload: Arc<dyn Any + Send + Sync>) -> CallbackCompletion {
        self.control
            .invoke_unserialized(InvocationRequest::rpc(payload), None)
            .await
    }
}

/// Errors a fixture driver can report before invoking a callback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FixtureError {
    UnknownRegistration(RegistrationId),
}

impl fmt::Display for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRegistration(id) => write!(f, "no callback registered with id {id}"),
        }
    }
}

impl std::error::Error for FixtureError {}

/// Deterministic driver for a registry's fixture controls.
pub struct FixtureDriver {
    registry: CallbackRegistry,
    observer: Arc<dyn CallbackObserver>,
}

impl FixtureDriver {
    pub fn new(registry: CallbackRegistry, observer: Arc<dyn CallbackObserver>) -> Self {
        Self { registry, observer }
    }

    pub fn registry(&self) -> &CallbackRegistry {
        &self.registry
    }

    pub fn registrations(&self) -> Vec<Arc<RegisteredCallback>> {
        self.registry.registrations()
    }

    /// Invoke one registration and await its completion.
    pub async fn invoke(&self, id: &RegistrationId) -> Result<CallbackCompletion, FixtureError> {
        let registration = self
            .registry
            .get(id)
            .ok_or_else(|| FixtureError::UnknownRegistration(id.clone()))?;
        self.observer.on_registration(registration.metadata());
        Ok(registration.invoke(Arc::clone(&self.observer)).await)
    }

    /// Invoke every registration in catalog order, awaiting each before the
    /// next. No timer, sleep, or wall-clock advancement is involved.
    pub async fn invoke_all(&self) -> Vec<CallbackCompletion> {
        let registrations = self.registry.registrations();
        for registration in &registrations {
            self.observer.on_registration(registration.metadata());
        }
        let mut completions = Vec::with_capacity(registrations.len());
        for registration in registrations {
            completions.push(registration.invoke(Arc::clone(&self.observer)).await);
        }
        completions
    }

    /// Wait until production wiring has finished registering callbacks, then
    /// invoke every registration. Fixture tests use this instead of polling
    /// for selected names.
    pub async fn invoke_all_once_ready(&self) -> Vec<CallbackCompletion> {
        self.registry.wait_until_catalog_complete().await;
        self.invoke_all().await
    }
}

thread_local! {
    static PREFERRED_REGISTRATION_NAME: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Give the next callback registered on this thread an explicit name.
///
/// Used by thin production wiring that already knows the callback's stable
/// name, while the common sweep scaffold supplies the invoker.
pub fn with_registration_name<R>(name: &'static str, work: impl FnOnce() -> R) -> R {
    struct Restore(Option<&'static str>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PREFERRED_REGISTRATION_NAME.with(|slot| slot.set(self.0));
        }
    }
    let previous = PREFERRED_REGISTRATION_NAME.with(|slot| slot.replace(Some(name)));
    let _restore = Restore(previous);
    work()
}

pub(crate) fn preferred_registration_name() -> Option<&'static str> {
    PREFERRED_REGISTRATION_NAME.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_spec_defaults_to_manual_identity() {
        let spec = RegistrationSpec::new("alpha", CallbackKind::Sweep, Schedule::Manual);
        assert_eq!(spec.id, RegistrationId::new("alpha"));
        assert_eq!(spec.name, "alpha");
    }

    #[test]
    fn fixture_scheduling_is_opt_in() {
        assert_eq!(CallbackRegistry::new().scheduling_mode(), SchedulingMode::Automatic);
        assert_eq!(
            CallbackRegistry::for_fixtures().scheduling_mode(),
            SchedulingMode::Fixture
        );
        let registry = CallbackRegistry::new();
        registry.set_scheduling_mode(SchedulingMode::Fixture);
        assert_eq!(registry.scheduling_mode(), SchedulingMode::Fixture);
    }

    #[test]
    fn fixed_schedule_reports_interval_and_zero_initial_delay() {
        let schedule = Schedule::fixed(Duration::from_secs(30));
        assert_eq!(schedule.interval(), Some(Duration::from_secs(30)));
        assert_eq!(schedule.initial_delay(), Duration::ZERO);
    }
}
