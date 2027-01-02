//! Bounded Grok ACP cancel-and-wait before a host-owned `kill_session_verified`.
//!
//! Spoke Grok workers are stopped here, not by the engine's local tmux reap.
//! An open turn must be cancelled with the driver's interrupt plan and given a
//! short window to emit `turn_completed` into `updates.jsonl` so the spoke
//! transcript observer can journal usage before the session is destroyed.

use super::exact_target;
use boss_engine_driver::DriverRegistry;
use boss_engine_driver::grok::{
    GROK_TEARDOWN_POLL_INTERVAL, GROK_TEARDOWN_SETTLE_WINDOW, GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON, GrokSettleStatus,
    GrokSettleTails, GrokSettleTransport, GrokTurnProgress, remaining_budget, settle_open_turn, timeout_remaining,
};
use boss_tmux::Tmux;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrokSettleOutcome {
    Skipped,
    Completed,
    TimedOut,
}

impl GrokSettleOutcome {
    pub(crate) fn usage_unavailable_reason(self) -> Option<String> {
        match self {
            Self::TimedOut => Some(GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON.to_owned()),
            Self::Skipped | Self::Completed => None,
        }
    }
}

fn settle_window() -> Duration {
    #[cfg(test)]
    if let Some(window) = SETTLE_WINDOW_OVERRIDE.with(std::cell::Cell::get) {
        return window;
    }
    GROK_TEARDOWN_SETTLE_WINDOW
}

#[cfg(test)]
thread_local! {
    static SETTLE_WINDOW_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    static LOOKUP_BUDGET_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    static LOOKUP_DELAY_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    static FIRST_POLL_DELAY_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    static LAST_SETTLE_DIAG: std::cell::RefCell<Option<GrokSettleDiag>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct GrokSettleDiag {
    pub window: Duration,
    pub lookup_elapsed: Duration,
    pub first_poll_at: Option<Duration>,
    pub remaining_before_interrupt: Option<Duration>,
    pub interrupt_at: Option<Duration>,
    pub keys: Vec<&'static str>,
    pub total_elapsed: Duration,
    pub outcome: String,
}

#[cfg(test)]
impl GrokSettleDiag {
    pub(crate) fn line(&self, test: &str) -> String {
        let remaining = self
            .remaining_before_interrupt
            .map(|d| format!("{:.1}ms", d.as_secs_f64() * 1000.0))
            .unwrap_or_else(|| "none".to_owned());
        format!(
            "HOST_EXEC_FLAKE_DIAG {test} window={:.1}ms lookup_elapsed={:.1}ms first_poll_at={} \
             remaining_before_interrupt={remaining} interrupt_at={} keys={:?} total_elapsed={:.1}ms outcome={}",
            self.window.as_secs_f64() * 1000.0,
            self.lookup_elapsed.as_secs_f64() * 1000.0,
            self.first_poll_at
                .map(|d| format!("{:.1}ms", d.as_secs_f64() * 1000.0))
                .unwrap_or_else(|| "none".to_owned()),
            self.interrupt_at
                .map(|d| format!("{:.1}ms", d.as_secs_f64() * 1000.0))
                .unwrap_or_else(|| "none".to_owned()),
            self.keys,
            self.total_elapsed.as_secs_f64() * 1000.0,
            self.outcome,
        )
    }
}

#[cfg(test)]
pub(crate) fn last_settle_diag() -> Option<GrokSettleDiag> {
    LAST_SETTLE_DIAG.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
pub(crate) struct SettleWindowGuard;

#[cfg(test)]
impl Drop for SettleWindowGuard {
    fn drop(&mut self) {
        SETTLE_WINDOW_OVERRIDE.with(|cell| cell.set(None));
    }
}

#[cfg(test)]
pub(crate) fn override_settle_window(window: Duration) -> SettleWindowGuard {
    SETTLE_WINDOW_OVERRIDE.with(|cell| cell.set(Some(window)));
    SettleWindowGuard
}

#[cfg(test)]
pub(crate) struct LookupBudgetGuard;

#[cfg(test)]
impl Drop for LookupBudgetGuard {
    fn drop(&mut self) {
        LOOKUP_BUDGET_OVERRIDE.with(|cell| cell.set(None));
    }
}

#[cfg(test)]
pub(crate) fn override_lookup_budget(budget: Duration) -> LookupBudgetGuard {
    LOOKUP_BUDGET_OVERRIDE.with(|cell| cell.set(Some(budget)));
    LookupBudgetGuard
}

#[cfg(test)]
pub(crate) struct LookupDelayGuard;

#[cfg(test)]
impl Drop for LookupDelayGuard {
    fn drop(&mut self) {
        LOOKUP_DELAY_OVERRIDE.with(|cell| cell.set(None));
    }
}

#[cfg(test)]
pub(crate) fn override_lookup_delay(delay: Duration) -> LookupDelayGuard {
    LOOKUP_DELAY_OVERRIDE.with(|cell| cell.set(Some(delay)));
    LookupDelayGuard
}

#[cfg(test)]
pub(crate) struct FirstPollDelayGuard;

#[cfg(test)]
impl Drop for FirstPollDelayGuard {
    fn drop(&mut self) {
        FIRST_POLL_DELAY_OVERRIDE.with(|cell| cell.set(None));
    }
}

#[cfg(test)]
pub(crate) fn override_first_poll_delay(delay: Duration) -> FirstPollDelayGuard {
    FIRST_POLL_DELAY_OVERRIDE.with(|cell| cell.set(Some(delay)));
    FirstPollDelayGuard
}

pub(crate) async fn settle_open_grok_turn(
    tmux: &Tmux,
    session: &str,
    grok_home: Option<&Path>,
    execution_id: &str,
    driver_id: &str,
) -> GrokSettleOutcome {
    if driver_id != boss_engine_driver::grok::TRANSCRIPT_DRIVER_SLUG {
        return GrokSettleOutcome::Skipped;
    }
    let Ok(driver) = DriverRegistry::default().require(driver_id) else {
        return GrokSettleOutcome::Skipped;
    };
    let Some(home) = grok_home.map(Path::to_path_buf) else {
        return GrokSettleOutcome::Skipped;
    };
    let window = settle_window();
    let started = Instant::now();
    let lookup_started = tokio::time::Instant::now();
    let separate_lookup_budget = {
        #[cfg(test)]
        {
            LOOKUP_BUDGET_OVERRIDE.with(std::cell::Cell::get)
        }
        #[cfg(not(test))]
        {
            None::<Duration>
        }
    };
    let lookup_deadline = lookup_started + separate_lookup_budget.unwrap_or(window);
    #[cfg(test)]
    if let Some(delay) = LOOKUP_DELAY_OVERRIDE.with(std::cell::Cell::get) {
        tokio::time::sleep(delay).await;
    }
    let session_files = match timeout_remaining(
        lookup_deadline,
        tokio::task::spawn_blocking(move || boss_engine_driver::grok::session_files_for_home(&home)),
    )
    .await
    {
        Some(Ok(Some(paths))) => paths,
        Some(Ok(None)) => return GrokSettleOutcome::Skipped,
        Some(Err(_)) | None => {
            tracing::warn!(
                execution_id,
                session,
                settle_window_secs = window.as_secs_f64(),
                lookup_elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                reason = GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON,
                "grok teardown: resolving session files timed out; proceeding with kill",
            );
            #[cfg(test)]
            LAST_SETTLE_DIAG.with(|cell| {
                *cell.borrow_mut() = Some(GrokSettleDiag {
                    window,
                    lookup_elapsed: started.elapsed(),
                    first_poll_at: None,
                    remaining_before_interrupt: None,
                    interrupt_at: None,
                    keys: Vec::new(),
                    total_elapsed: started.elapsed(),
                    outcome: "lookup_timeout".to_owned(),
                });
            });
            return GrokSettleOutcome::TimedOut;
        }
    };
    let lookup_elapsed = started.elapsed();
    let deadline = if separate_lookup_budget.is_some() {
        tokio::time::Instant::now() + window
    } else {
        lookup_started + window
    };

    struct HostSettleTransport<'a> {
        tails: GrokSettleTails,
        tmux: &'a Tmux,
        target: String,
        execution_id: &'a str,
        session: &'a str,
        started: Instant,
        deadline: tokio::time::Instant,
        first_poll_at: Option<Duration>,
        remaining_before_interrupt: Option<Duration>,
        interrupt_at: Option<Duration>,
        keys: Vec<&'static str>,
    }

    #[async_trait::async_trait]
    impl GrokSettleTransport for HostSettleTransport<'_> {
        type Error = anyhow::Error;

        async fn poll(&mut self, progress: &mut GrokTurnProgress) {
            #[cfg(test)]
            if self.first_poll_at.is_none()
                && let Some(delay) = FIRST_POLL_DELAY_OVERRIDE.with(std::cell::Cell::get)
            {
                tokio::time::sleep(delay).await;
            }
            self.tails.poll(progress).await;
            if self.first_poll_at.is_none() {
                self.first_poll_at = Some(self.started.elapsed());
            }
        }

        async fn send_key(&mut self, key: &'static str) -> Result<(), Self::Error> {
            if self.interrupt_at.is_none() {
                self.interrupt_at = Some(self.started.elapsed());
            }
            self.keys.push(key);
            self.tmux.send_key(&self.target, key).await
        }

        fn on_cancel_start(&mut self, progress: &GrokTurnProgress) {
            self.remaining_before_interrupt = Some(remaining_budget(self.deadline));
            tracing::info!(
                execution_id = self.execution_id,
                session = self.session,
                turn_started = progress.events.started,
                turn_ended = progress.events.ended,
                turn_completed = progress.updates.completed,
                "grok teardown: cancelling open Grok ACP turn before kill",
            );
        }

        fn on_send_error(&mut self, error: Self::Error) {
            tracing::warn!(
                execution_id = self.execution_id,
                session = self.session,
                error = %format!("{error:#}"),
                "grok teardown: failed sending interrupt to Grok session before kill; skipping settle wait",
            );
        }
    }

    let mut transport = HostSettleTransport {
        tails: GrokSettleTails::new(Some(session_files.0), Some(session_files.1), "host grok teardown"),
        tmux,
        target: exact_target(session),
        execution_id,
        session,
        started,
        deadline,
        first_poll_at: None,
        remaining_before_interrupt: None,
        interrupt_at: None,
        keys: Vec::new(),
    };
    let result = settle_open_turn(
        deadline,
        GROK_TEARDOWN_POLL_INTERVAL,
        driver.interrupt_plan(),
        &mut transport,
    )
    .await;

    let outcome = match result.status {
        GrokSettleStatus::Skipped => GrokSettleOutcome::Skipped,
        GrokSettleStatus::Completed { .. } => GrokSettleOutcome::Completed,
        GrokSettleStatus::TimedOut => {
            tracing::warn!(
                execution_id,
                session,
                turn_started = result.progress.events.started,
                turn_ended = result.progress.events.ended,
                turn_completed = result.progress.updates.completed,
                settle_window_secs = window.as_secs_f64(),
                lookup_elapsed_ms = lookup_elapsed.as_secs_f64() * 1000.0,
                total_elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
                first_poll_at_ms = transport.first_poll_at.map(|d| d.as_secs_f64() * 1000.0),
                interrupt_at_ms = transport.interrupt_at.map(|d| d.as_secs_f64() * 1000.0),
                keys = ?transport.keys,
                remaining_before_interrupt_ms = transport
                    .remaining_before_interrupt
                    .map(|d| d.as_secs_f64() * 1000.0),
                reason = GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON,
                "grok teardown: turn_completed did not arrive before settle bound; proceeding with kill",
            );
            GrokSettleOutcome::TimedOut
        }
    };
    #[cfg(test)]
    LAST_SETTLE_DIAG.with(|cell| {
        *cell.borrow_mut() = Some(GrokSettleDiag {
            window,
            lookup_elapsed,
            first_poll_at: transport.first_poll_at,
            remaining_before_interrupt: transport.remaining_before_interrupt,
            interrupt_at: transport.interrupt_at,
            keys: transport.keys,
            total_elapsed: started.elapsed(),
            outcome: format!("{outcome:?}"),
        });
    });
    outcome
}
