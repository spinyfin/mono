use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::registry::{
    CallbackCompletion, CallbackOutcome, CallbackRegistry, InvocationTrigger, RegistrationId, RegistrationMetadata,
};

tokio::task_local! {
    static CURRENT_REGISTRY: CallbackRegistry;
    static CURRENT_INVOCATION: InvocationContext;
}

/// Number of live callback scopes with an observer. This keeps the SQLite
/// trace hook's no-observer path to one relaxed atomic load.
static OBSERVER_SCOPES: AtomicUsize = AtomicUsize::new(0);

struct ObserverScope;

impl ObserverScope {
    fn enter(invocation: &InvocationContext) -> Option<Self> {
        invocation.observer.is_some().then(|| {
            OBSERVER_SCOPES.fetch_add(1, Ordering::Relaxed);
            Self
        })
    }
}

impl Drop for ObserverScope {
    fn drop(&mut self) {
        OBSERVER_SCOPES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The observer surface a fixture driver uses to watch a registered callback.
///
/// Implementations must be cheap and must not call back into the work DB from
/// [`on_statement`](Self::on_statement): it runs synchronously inside SQLite's
/// statement trace. [`on_completion`](Self::on_completion) runs after the
/// callback future has finished.
pub trait CallbackObserver: Send + Sync + 'static {
    /// Called once for each registration before a fixture invocation.
    fn on_registration(&self, _registration: &RegistrationMetadata) {}

    /// Called immediately before the callback future starts.
    fn on_invocation_started(&self, _registration: &RegistrationId) {}

    /// Called for every SQL statement SQLite finishes inside this callback.
    fn on_statement(&self, _registration: &RegistrationId, _sql: &str) {}

    /// Called after the callback future has finished, including its statement
    /// count and the trigger that ran it.
    fn on_completion(&self, _completion: &CallbackCompletion) {}
}

/// Context attached to the callback currently running on this task.
#[derive(Clone)]
pub struct InvocationContext {
    pub(crate) metadata: Arc<RegistrationMetadata>,
    pub(crate) observer: Option<Arc<dyn CallbackObserver>>,
    pub(crate) registry: Option<CallbackRegistry>,
    pub(crate) statement_count: Arc<AtomicUsize>,
    pub(crate) started_at: Instant,
}

impl InvocationContext {
    pub(crate) fn new(
        metadata: Arc<RegistrationMetadata>,
        observer: Option<Arc<dyn CallbackObserver>>,
        registry: Option<CallbackRegistry>,
    ) -> Self {
        Self {
            metadata,
            observer,
            registry,
            statement_count: Arc::new(AtomicUsize::new(0)),
            started_at: Instant::now(),
        }
    }

    pub fn registration_id(&self) -> &RegistrationId {
        &self.metadata.id
    }

    pub fn registration_name(&self) -> &str {
        &self.metadata.name
    }

    pub fn observer(&self) -> Option<&Arc<dyn CallbackObserver>> {
        self.observer.as_ref()
    }

    pub fn statement_count(&self) -> usize {
        self.statement_count.load(Ordering::Relaxed)
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub(crate) fn record_statement(&self, sql: &str) {
        self.statement_count.fetch_add(1, Ordering::Relaxed);
        if let Some(observer) = &self.observer {
            observer.on_statement(&self.metadata.id, sql);
        }
    }

    pub(crate) async fn scope<F: Future>(self, future: F) -> F::Output {
        let registry = self.registry.clone();
        let context = CallbackContext {
            registry,
            invocation: Some(self),
        };
        context.scope(future).await
    }
}

/// The currently active registration, when called from inside a callback.
pub fn current_invocation() -> Option<InvocationContext> {
    CURRENT_INVOCATION.try_with(Clone::clone).ok()
}

/// The id of the callback running on this task, if any.
pub fn current_registration_id() -> Option<RegistrationId> {
    current_invocation().map(|invocation| invocation.metadata.id.clone())
}

/// The registry installed on this task, if any.
pub fn current_registry() -> Option<CallbackRegistry> {
    CURRENT_REGISTRY.try_with(Clone::clone).ok()
}

/// True when the active callback has an observer that wants SQL text.
pub fn statement_observer_active() -> bool {
    if OBSERVER_SCOPES.load(Ordering::Relaxed) == 0 {
        return false;
    }
    CURRENT_INVOCATION
        .try_with(|invocation| invocation.observer.is_some())
        .unwrap_or(false)
}

/// Report one statement to the active callback's observer.
///
/// This is a no-op outside an observed callback. The caller only supplies SQL
/// text; the observer contract decides whether it is recorded or checked.
pub fn observe_statement(sql: &str) {
    if let Ok(invocation) = CURRENT_INVOCATION.try_with(Clone::clone) {
        invocation.record_statement(sql);
    }
}

/// Captured task-local callback context, for propagation across a spawn.
#[derive(Clone, Default)]
pub struct CallbackContext {
    pub(crate) registry: Option<CallbackRegistry>,
    pub(crate) invocation: Option<InvocationContext>,
}

impl CallbackContext {
    /// Capture the callback registry and invocation visible on this task.
    ///
    /// Use this for work the callback awaits, such as a blocking task, so its
    /// statements are attributed to the same registration.
    pub fn capture() -> Self {
        Self {
            registry: current_registry(),
            invocation: current_invocation(),
        }
    }

    /// Capture only the registry for detached background work.
    ///
    /// A detached task may outlive the callback that spawned it. It must stay
    /// able to register callbacks, but it must not keep attributing statements
    /// to a completion that has already been recorded.
    pub fn capture_registration() -> Self {
        Self {
            registry: current_registry(),
            invocation: None,
        }
    }

    /// Run a future with the captured contexts installed.
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        let _observer_scope = self.invocation.as_ref().and_then(ObserverScope::enter);
        match (self.registry, self.invocation) {
            (Some(registry), Some(invocation)) => {
                CURRENT_REGISTRY
                    .scope(registry, CURRENT_INVOCATION.scope(invocation, future))
                    .await
            }
            (Some(registry), None) => CURRENT_REGISTRY.scope(registry, future).await,
            (None, Some(invocation)) => CURRENT_INVOCATION.scope(invocation, future).await,
            (None, None) => future.await,
        }
    }

    /// Run synchronous work with the captured contexts installed.
    pub fn sync_scope<R>(self, work: impl FnOnce() -> R) -> R {
        let _observer_scope = self.invocation.as_ref().and_then(ObserverScope::enter);
        match (self.registry, self.invocation) {
            (Some(registry), Some(invocation)) => {
                CURRENT_REGISTRY.sync_scope(registry, || CURRENT_INVOCATION.sync_scope(invocation, work))
            }
            (Some(registry), None) => CURRENT_REGISTRY.sync_scope(registry, work),
            (None, Some(invocation)) => CURRENT_INVOCATION.sync_scope(invocation, work),
            (None, None) => work(),
        }
    }
}

/// Helper used by the registry's fixture controls.
pub(crate) fn completion(
    metadata: &RegistrationMetadata,
    outcome: CallbackOutcome,
    statement_count: usize,
    elapsed: Duration,
    trigger: InvocationTrigger,
) -> CallbackCompletion {
    CallbackCompletion {
        registration_id: metadata.id.clone(),
        outcome,
        statement_count,
        elapsed,
        trigger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn current_registration_is_visible_inside_scope() {
        let registry = CallbackRegistry::new();
        let metadata = Arc::new(RegistrationMetadata {
            id: RegistrationId::new("test"),
            name: "test".to_owned(),
            kind: crate::CallbackKind::Sweep,
            schedule: crate::Schedule::Manual,
            source: None,
        });
        let context = InvocationContext::new(metadata, None, Some(registry.clone()));
        context
            .scope(async {
                assert_eq!(current_registration_id(), Some(RegistrationId::new("test")));
                assert!(current_registry().is_some());
            })
            .await;
        assert!(current_registration_id().is_none());
    }
}
