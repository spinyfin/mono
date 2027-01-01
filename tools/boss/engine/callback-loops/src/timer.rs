//! Registered fixed-interval and adaptive timers.

use std::future::Future;
use std::panic::Location;
use std::sync::Arc;
use std::time::Duration;

use boss_engine_callback_registry::{
    CallbackFn, CallbackFuture, CallbackKind, CallbackOutcome, FixtureControl, InvocationRequest, RegistrationSpec,
    Schedule,
};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::{LoopRunner, RegisteredLoop, fixture_scheduling, parked};

/// How often an adaptive timer re-reads its cadence while waiting.
const CADENCE_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// What a timer registers itself as. The kind is [`CallbackKind::Sweep`] unless
/// [`with_kind`](Self::with_kind) says otherwise.
#[derive(Clone, Copy, Debug)]
pub struct Callback {
    name: Option<&'static str>,
    kind: CallbackKind,
}

impl Callback {
    /// Register under a stable name.
    pub fn named(name: &'static str) -> Self {
        Self {
            name: Some(name),
            kind: CallbackKind::Sweep,
        }
    }

    /// Name the registration after the source location that starts the timer,
    /// as [`RegistrationSpec::for_caller`] does. A `#[track_caller]` wrapper
    /// passes its own caller's location through.
    pub fn at_call_site() -> Self {
        Self {
            name: None,
            kind: CallbackKind::Sweep,
        }
    }

    pub fn with_kind(mut self, kind: CallbackKind) -> Self {
        self.kind = kind;
        self
    }

    fn register(
        self,
        caller: &'static Location<'static>,
        schedule: Schedule,
        callback: Arc<CallbackFn>,
    ) -> FixtureControl {
        let spec = match self.name {
            Some(name) => RegistrationSpec::new(name, self.kind, schedule).with_source(caller),
            None => RegistrationSpec::for_caller(caller, self.kind, schedule),
        };
        match boss_engine_callback_registry::current_registry() {
            Some(registry) => registry.register_callback(spec, callback).fixture_control(),
            None => FixtureControl::standalone(spec, callback),
        }
    }
}

/// How a fixed timer spaces its passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cadence {
    /// [`tokio::time::interval`] ticks: passes aim for a fixed grid, so a slow
    /// pass does not push later ones back. The value says what happens to
    /// ticks a slow pass misses; see [`FixedTimer::missed_tick_behavior`].
    Ticks(MissedTickBehavior),
    /// Sleep for the interval after each pass returns.
    AfterPass,
}

/// Timing of a fixed-interval timer. The first pass runs as soon as the timer
/// starts unless an [`initial_delay`](Self::initial_delay) is set.
#[derive(Clone)]
pub struct FixedTimer {
    interval: Duration,
    initial_delay: Duration,
    cadence: Cadence,
    parked: bool,
    stop_when: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl FixedTimer {
    fn new(interval: Duration, cadence: Cadence) -> Self {
        Self {
            interval,
            initial_delay: Duration::ZERO,
            cadence,
            parked: false,
            stop_when: None,
        }
    }

    /// Passes on [`Cadence::Ticks`]. The interval must not be zero.
    pub fn ticks(interval: Duration) -> Self {
        Self::new(interval, Cadence::Ticks(MissedTickBehavior::Burst))
    }

    /// Passes on [`Cadence::AfterPass`].
    pub fn after_pass(interval: Duration) -> Self {
        Self::new(interval, Cadence::AfterPass)
    }

    /// How [`Cadence::Ticks`] recovers after a pass overruns its interval. The
    /// default is tokio's, [`MissedTickBehavior::Burst`]: missed passes run
    /// back to back until the timer catches up. [`Cadence::AfterPass`] has no
    /// ticks to miss and ignores this.
    pub fn missed_tick_behavior(mut self, behavior: MissedTickBehavior) -> Self {
        if let Cadence::Ticks(current) = &mut self.cadence {
            *current = behavior;
        }
        self
    }

    /// Wait this long before the first pass.
    pub fn initial_delay(mut self, delay: Duration) -> Self {
        self.initial_delay = delay;
        self
    }

    /// Register the callback without starting its timer when `parked` is true.
    pub fn parked_if(mut self, parked: bool) -> Self {
        self.parked = parked;
        self
    }

    /// End the loop, instead of running another pass, once `stop` returns true.
    pub fn stop_when(mut self, stop: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.stop_when = Some(Arc::new(stop));
        self
    }
}

/// Register `pass` and start its fixed-interval timer on `runner`.
///
/// The timer and any fixture driver invoke the same registered callback, so
/// their passes never overlap.
#[track_caller]
pub fn spawn_fixed<R, F, Fut>(runner: R, callback: Callback, timer: FixedTimer, pass: F) -> JoinHandle<()>
where
    R: LoopRunner,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = CallbackOutcome> + Send + 'static,
{
    let FixedTimer {
        interval,
        initial_delay,
        cadence,
        parked: keep_parked,
        stop_when,
    } = timer;
    let schedule = Schedule::Fixed {
        interval,
        initial_delay,
    };
    let control = callback.register(Location::caller(), schedule, erase(pass));
    if keep_parked || fixture_scheduling() {
        return parked();
    }
    runner.run(RegisteredLoop::new(move || {
        let control = control.clone();
        let stop_when = stop_when.clone();
        async move {
            let stopped = || stop_when.as_ref().is_some_and(|stop| stop());
            match cadence {
                Cadence::Ticks(missed_tick_behavior) => {
                    let mut ticker = tokio::time::interval_at(Instant::now() + initial_delay, interval);
                    ticker.set_missed_tick_behavior(missed_tick_behavior);
                    loop {
                        ticker.tick().await;
                        if stopped() {
                            return;
                        }
                        control.invoke_with(InvocationRequest::scheduled(), None).await;
                    }
                }
                Cadence::AfterPass => {
                    wait_initial_delay(initial_delay).await;
                    while !stopped() {
                        control.invoke_with(InvocationRequest::scheduled(), None).await;
                        tokio::time::sleep(interval).await;
                    }
                }
            }
        }
    }))
}

/// Register `pass` and start a timer whose next interval each pass chooses, in
/// [`CallbackOutcome::next_interval`] (one second when it names none).
///
/// While waiting, the timer re-reads `cadence` at most once a minute without
/// running a pass. A published interval replaces the pass's choice, and the
/// deadline stays relative to the last pass.
#[track_caller]
pub fn spawn_adaptive<R, F, Fut, C, CFut>(
    runner: R,
    callback: Callback,
    initial_delay: Duration,
    pass: F,
    cadence: C,
) -> JoinHandle<()>
where
    R: LoopRunner,
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = CallbackOutcome> + Send + 'static,
    C: FnMut() -> CFut + Send + 'static,
    CFut: Future<Output = Option<Duration>> + Send + 'static,
{
    let schedule = Schedule::Adaptive {
        initial_delay,
        cadence_poll_interval: CADENCE_POLL_INTERVAL,
    };
    let control = callback.register(Location::caller(), schedule, erase(pass));
    if fixture_scheduling() {
        return parked();
    }
    let cadence = Arc::new(tokio::sync::Mutex::new(cadence));
    runner.run(RegisteredLoop::new(move || {
        let control = control.clone();
        let cadence = Arc::clone(&cadence);
        async move {
            let mut cadence = cadence.lock().await;
            wait_initial_delay(initial_delay).await;
            loop {
                let completion = control.invoke_with(InvocationRequest::scheduled(), None).await;
                let interval = completion.outcome.next_interval.unwrap_or(Duration::from_secs(1));
                wait_for_cadence(interval, &mut *cadence).await;
            }
        }
    }))
}

/// Type-erase a pass. The lock is held for the whole pass.
fn erase<F, Fut>(pass: F) -> Arc<CallbackFn>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = CallbackOutcome> + Send + 'static,
{
    let pass = Arc::new(tokio::sync::Mutex::new(pass));
    Arc::new(move |_request: InvocationRequest| {
        let pass = Arc::clone(&pass);
        Box::pin(async move {
            let mut pass = pass.lock().await;
            pass().await
        }) as CallbackFuture
    })
}

async fn wait_initial_delay(delay: Duration) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
}

/// Wait until `interval` has passed since this call, re-reading the cadence
/// at most once per [`CADENCE_POLL_INTERVAL`].
async fn wait_for_cadence<C, Fut>(mut interval: Duration, cadence: &mut C)
where
    C: FnMut() -> Fut,
    Fut: Future<Output = Option<Duration>>,
{
    let started = Instant::now();
    loop {
        let deadline = started + interval;
        if Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + CADENCE_POLL_INTERVAL)).await;
        if let Some(current) = cadence().await {
            interval = current.max(Duration::from_secs(1));
        }
    }
}
