//! Production timers and event subscribers that register themselves in the
//! callback catalog.
//!
//! [`spawn_fixed`], [`spawn_adaptive`], [`spawn_subscriber`] and [`spawn_custom`] create the
//! loop's registration before starting it, and the loop drives that registered
//! callback. None of them accepts a loop without one, so these rules hold for
//! every consumer:
//!
//! - With a callback registry installed, the callback is listed in it. With
//!   none, the loop runs normally on a standalone control.
//! - When the registry uses fixture scheduling, the registration stays
//!   invokable and the timer, boot pass and receive loop stay parked.
//!
//! A runner is handed a [`RegisteredLoop`], which only those spawn functions
//! construct, so a runner cannot be used to start an unregistered loop.
//!
//! A [`LoopRunner`] chooses where the loop runs: once on the engine's task
//! scope ([`TaskScope`]), restarted after a panic ([`Supervised`]), or on a
//! consumer's own spawner.

mod custom;
mod subscriber;
mod timer;

use std::future::Future;

use boss_engine_callback_registry::{CallbackContext, SchedulingMode};
use tokio::task::JoinHandle;

pub use boss_engine_callback_registry::{CallbackKind, CallbackOutcome, RegistrationSpec, Schedule};
pub use custom::{CustomCallback, spawn_custom};
pub use subscriber::{Subscriber, spawn_subscriber};
pub use timer::{Cadence, Callback, FixedTimer, spawn_adaptive, spawn_fixed};

/// A loop whose callback is already registered. Only this crate's spawn
/// functions construct one.
pub struct RegisteredLoop<F> {
    make_loop: F,
}

impl<F> RegisteredLoop<F> {
    pub(crate) fn new(make_loop: F) -> Self {
        Self { make_loop }
    }

    /// Build one run of the loop. A runner that never restarts calls this once.
    pub fn start<Fut>(&mut self) -> Fut
    where
        F: FnMut() -> Fut,
    {
        (self.make_loop)()
    }
}

/// Where a production loop runs.
pub trait LoopRunner {
    /// Spawn the loop, building each run with [`RegisteredLoop::start`].
    ///
    /// A runner that spawns from this call itself, with a `#[track_caller]`
    /// spawn function, attributes the task to the code that started the loop.
    #[track_caller]
    fn run<F, Fut>(self, registered: RegisteredLoop<F>) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static;
}

/// Run once on the engine's task scope. A panic ends the loop.
#[derive(Clone, Copy, Debug, Default)]
pub struct TaskScope;

/// Run directly on Tokio when the existing owner manages cancellation itself.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tokio;

impl LoopRunner for Tokio {
    fn run<F, Fut>(self, mut registered: RegisteredLoop<F>) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(CallbackContext::capture_registration().scope(registered.start()))
    }
}

impl LoopRunner for TaskScope {
    fn run<F, Fut>(self, mut registered: RegisteredLoop<F>) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        boss_task_scope::spawn(registered.start())
    }
}

/// Run under [`boss_event_bus::spawn_supervised`], which rebuilds the loop with
/// backoff after a panic. A rebuilt loop starts over, so its initial delay,
/// first pass or boot pass happen again. The registration is kept.
///
/// The name labels the restart log line.
#[derive(Clone, Copy, Debug)]
pub struct Supervised(pub &'static str);

impl LoopRunner for Supervised {
    fn run<F, Fut>(self, mut registered: RegisteredLoop<F>) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        boss_event_bus::spawn_supervised(self.0, move || registered.start())
    }
}

/// Run `work` on the blocking pool as part of the current callback invocation,
/// so statements it issues there are attributed to the callback.
///
/// This carries the callback context only. A caller that also needs database
/// attribution uses the database layer's own blocking helper.
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let context = CallbackContext::capture();
    tokio::task::spawn_blocking(move || context.sync_scope(work))
}

/// True when the current callback registry parks timers and schedulers.
pub fn fixture_scheduling() -> bool {
    boss_engine_callback_registry::current_registry()
        .is_some_and(|registry| registry.scheduling_mode() == SchedulingMode::Fixture)
}

/// Stands in for a loop that must not run: it stays pending until aborted.
fn parked() -> JoinHandle<()> {
    tokio::spawn(std::future::pending())
}
