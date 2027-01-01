//! Ownership of engine background tasks, including tasks spawned by other tasks.
//!
//! A scope cancels and drains its tasks while Tokio's drivers are still alive.
//! Outside a scope, `spawn` has Tokio's usual behavior (useful for standalone
//! subsystem tests). Blocking work remains subject to the engine's bounded
//! runtime shutdown; it must not start asynchronous engine work of its own.

use std::collections::HashMap;
use std::future::Future;
use std::panic::Location;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

tokio::task_local! {
    static CURRENT: Arc<Shared>;
}

/// How long scope shutdown waits for tasks to drain before giving up. Tasks
/// stuck in synchronous work cannot be aborted, and an unbounded wait here
/// would run ahead of (and defeat) the engine's bounded runtime shutdown.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct Entry {
    abort: Option<AbortHandle>,
    spawned_at: &'static Location<'static>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    tasks: HashMap<u64, Entry>,
}

#[derive(Default)]
struct Shared {
    /// Flips once per engine lifetime; kept outside the registry mutex so the
    /// per-poll check in `Tracked` does not contend on it.
    closed: AtomicBool,
    /// Set once a drain has hit its deadline, so later shutdown calls (the
    /// explicit one and `run`'s own) do not each pay the full timeout again.
    drain_timed_out: AtomicBool,
    state: Mutex<State>,
    changed: Notify,
}

impl Shared {
    fn cancel(&self) {
        let tasks: Vec<_> = {
            let state = self.state.lock().unwrap();
            self.closed.store(true, Ordering::Release);
            state.tasks.values().filter_map(|entry| entry.abort.clone()).collect()
        };
        // Tokio can drop a cancelled task synchronously during runtime teardown.
        // Never hold the registry lock while running task destructors.
        for task in tasks {
            task.abort();
        }
        self.changed.notify_waiters();
    }

    async fn cancelled(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }

    /// Cancel everything and wait for tasks to drain, up to `timeout`. On
    /// expiry the stragglers are logged and left to the runtime's own bounded
    /// teardown.
    async fn shutdown(&self, timeout: Duration) {
        self.cancel();
        if self.drain_timed_out.load(Ordering::Acquire) {
            return;
        }
        if tokio::time::timeout(timeout, self.drained()).await.is_err() {
            self.drain_timed_out.store(true, Ordering::Release);
            let stuck: Vec<String> = self
                .state
                .lock()
                .unwrap()
                .tasks
                .values()
                .map(|entry| entry.spawned_at.to_string())
                .collect();
            tracing::error!(
                remaining = stuck.len(),
                ?timeout,
                spawned_at = ?stuck,
                "engine task scope did not drain before the deadline; continuing shutdown"
            );
        }
    }

    async fn drained(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.state.lock().unwrap().tasks.is_empty() {
                return;
            }
            changed.await;
        }
    }
}

/// Cancels tasks even if the caller drops the owning server future early.
/// Normal exits additionally await all task destructors through `run`.
struct Owner(Arc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Locations of tasks currently registered in this engine scope.
///
/// Empty outside a [`run`] scope. Tests use this to check that
/// `#[track_caller]` spawn attribution names the originating call site.
pub fn live_spawn_locations() -> Vec<&'static Location<'static>> {
    CURRENT
        .try_with(|shared| {
            shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .tasks
                .values()
                .map(|entry| entry.spawned_at)
                .collect()
        })
        .unwrap_or_default()
}

/// Run one engine lifetime, draining tasks on both successful and error returns.
pub async fn run<F: Future>(future: F) -> F::Output {
    let owner = Owner(Arc::default());
    let output = CURRENT.scope(owner.0.clone(), future).await;
    owner.0.shutdown(DRAIN_TIMEOUT).await;
    output
}

/// Close the current scope before shutdown bookkeeping begins. New work is
/// cancelled too, including work spawned by a cancelled task's destructor.
/// Call from the scope's owning future, never from one of its spawned tasks.
pub async fn shutdown() {
    if let Ok(shared) = CURRENT.try_with(Arc::clone) {
        shared.shutdown(DRAIN_TIMEOUT).await;
    }
}

/// Tokio-compatible spawn that inherits the current engine's task ownership.
#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Detached work inherits the callback registry so it can register its own
    // callbacks, but not an active invocation: its statements must not leak
    // into a completion recorded when the spawning callback returned.
    let future = boss_engine_callback_registry::CallbackContext::capture_registration().scope(future);
    let Ok(shared) = CURRENT.try_with(Arc::clone) else {
        return tokio::spawn(future);
    };
    register(
        shared.clone(),
        future,
        true,
        |future| tokio::spawn(CURRENT.scope(shared, future)),
        JoinHandle::abort_handle,
    )
}

/// Spawn into a caller-owned join set while retaining engine shutdown ownership.
/// Dropping the set aborts its children; the scope also waits for their cleanup.
#[track_caller]
pub fn spawn_into<F>(set: &mut JoinSet<F::Output>, future: F) -> AbortHandle
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let future = boss_engine_callback_registry::CallbackContext::capture_registration().scope(future);
    let Ok(shared) = CURRENT.try_with(Arc::clone) else {
        return set.spawn(future);
    };
    register(
        shared.clone(),
        future,
        true,
        |future| set.spawn(CURRENT.scope(shared, future)),
        Clone::clone,
    )
}

/// Drive a read-handler future on the blocking pool without losing its engine
/// scope. Unlike pure blocking work, these handlers can poll timers and spawn
/// children, so they must cancel and drain before the runtime's drivers stop.
/// Synchronous portions finish their current poll before cancellation is seen.
#[track_caller]
pub fn spawn_blocking_future<F>(future: F) -> JoinHandle<Option<F::Output>>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let runtime = tokio::runtime::Handle::current();
    let callback_context = boss_engine_callback_registry::CallbackContext::capture();
    let Ok(shared) = CURRENT.try_with(Arc::clone) else {
        return tokio::task::spawn_blocking(move || Some(runtime.block_on(callback_context.scope(future))));
    };
    let cancellation = shared.clone();
    let future = callback_context.scope(async move {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            output = future => Some(output),
        }
    });
    register(
        shared.clone(),
        future,
        false,
        |future| tokio::task::spawn_blocking(move || runtime.block_on(CURRENT.scope(shared, future))),
        JoinHandle::abort_handle,
    )
}

#[track_caller]
fn register<F, H>(
    shared: Arc<Shared>,
    future: F,
    suspend_when_closed: bool,
    spawn: impl FnOnce(Tracked<F>) -> H,
    abort_handle: impl FnOnce(&H) -> AbortHandle,
) -> H {
    // Reserve before spawning so shutdown also waits for registrations in
    // flight. Spawning into a closing runtime can synchronously drop the future,
    // so both spawn and abort must happen outside the registry lock.
    let spawned_at = Location::caller();
    let id = {
        let mut state = shared.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        state.tasks.insert(
            id,
            Entry {
                abort: None,
                spawned_at,
            },
        );
        id
    };
    let task = spawn(Tracked {
        future: Some(Box::pin(future)),
        shared: shared.clone(),
        id,
        suspend_when_closed,
    });
    let abort_handle = abort_handle(&task);
    let closed = {
        let mut state = shared.state.lock().unwrap();
        // A fast task may already have completed and removed its reservation.
        if let Some(entry) = state.tasks.get_mut(&id) {
            entry.abort = Some(abort_handle.clone());
        }
        // `cancel` sets `closed` while holding this lock, so either it saw the
        // handle above or we observe `closed` here.
        shared.closed.load(Ordering::Acquire)
    };
    if closed {
        abort_handle.abort();
    }
    task
}

struct Tracked<F> {
    future: Option<Pin<Box<F>>>,
    shared: Arc<Shared>,
    id: u64,
    suspend_when_closed: bool,
}

impl<F: Future> Future for Tracked<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // A spawn racing cancellation must never start new engine work.
        if self.suspend_when_closed && self.shared.closed.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        self.future.as_mut().unwrap().as_mut().poll(cx)
    }
}

impl<F> Drop for Tracked<F> {
    fn drop(&mut self) {
        struct Complete<'a>(&'a Shared, u64);
        impl Drop for Complete<'_> {
            fn drop(&mut self) {
                self.0.state.lock().unwrap().tasks.remove(&self.1);
                self.0.changed.notify_waiters();
            }
        }
        let _complete = Complete(&self.shared, self.id);
        // Finish user destructors before advertising that this task drained.
        // Those destructors may themselves spawn tasks into the closed scope.
        // Completion must also be recorded if one of them panics.
        CURRENT.sync_scope(self.shared.clone(), || drop(self.future.take()));
    }
}

#[cfg(test)]
mod tests;
