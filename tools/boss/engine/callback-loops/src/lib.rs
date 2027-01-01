//! Production timers and event subscribers that register themselves in the
//! callback catalog.
//!
//! [`spawn_fixed`], [`spawn_adaptive`] and [`spawn_subscriber`] each create the
//! loop's registration before starting it, and the loop drives that registered
//! callback. None of them accepts a loop without one, so these rules hold for
//! every consumer:
//!
//! - With a callback registry installed, the callback is listed in it. With
//!   none, the loop runs normally on a standalone control.
//! - When the registry uses fixture scheduling, the registration stays
//!   invokable and the timer, boot pass and receive loop stay parked.
//!
//! A [`LoopRunner`] chooses where the loop runs: once on the engine's task
//! scope ([`TaskScope`]), restarted after a panic ([`Supervised`]), or on a
//! consumer's own spawner.

mod subscriber;
mod timer;

use std::future::Future;

use boss_engine_callback_registry::{CallbackContext, SchedulingMode};
use tokio::task::JoinHandle;

pub use subscriber::{Subscriber, spawn_subscriber};
pub use timer::{Cadence, Callback, FixedTimer, spawn_adaptive, spawn_fixed};

/// Where a production loop runs.
pub trait LoopRunner {
    /// Start the loop. `make_loop` builds one run of it: a runner that never
    /// restarts calls it once.
    ///
    /// Implementations spawn from this call itself, so the task is attributed
    /// to the code that started the loop.
    #[track_caller]
    fn run<F, Fut>(self, make_loop: F) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static;
}

/// Run once on the engine's task scope. A panic ends the loop.
#[derive(Clone, Copy, Debug, Default)]
pub struct TaskScope;

impl LoopRunner for TaskScope {
    fn run<F, Fut>(self, mut make_loop: F) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        boss_task_scope::spawn(make_loop())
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
    fn run<F, Fut>(self, make_loop: F) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        boss_event_bus::spawn_supervised(self.0, make_loop)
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

fn fixture_scheduling() -> bool {
    boss_engine_callback_registry::current_registry()
        .is_some_and(|registry| registry.scheduling_mode() == SchedulingMode::Fixture)
}

/// Stands in for a loop that must not run: it stays pending until aborted.
fn parked() -> JoinHandle<()> {
    tokio::spawn(std::future::pending())
}
