//! Wall-clock instrumentation for engine cold start.
//!
//! Cold start used to be two adjacent log lines with nothing between them:
//! `engine-control token: ready` and, ~12 s later, `cube resolved from
//! bundle`. Every stall in between was unattributed. This module is the
//! one vocabulary every startup phase uses to say how long it took, so the
//! next regression shows up as a number on a named step instead of a gap.
//!
//! [`StartupTimeline`] brackets a sequence of steps inside one phase
//! (`pre_bind`, `post_bind`, `server_state`) and logs each step's own
//! duration plus the running total since the phase began. A step is logged
//! unconditionally: the point is a complete ledger, not an alarm, and the
//! phases are short lists of coarse steps.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use boss_protocol::{StartupTimingLedger, StartupTimingStep};

/// Running ledger for one startup phase. Create with [`Self::begin`], call
/// [`Self::mark`] after each step completes, and [`Self::finish`] when the
/// phase is over. Cold-start calls log at `info`; recurring phases created with
/// [`Self::begin_runtime`] log at `debug`. [`Self::finish`] returns
/// the same numbers so they can be served on `boss engine status --json`.
pub struct StartupTimeline {
    phase: &'static str,
    runtime: bool,
    started: Instant,
    last_mark: Instant,
    steps: Vec<StartupTimingStep>,
}

impl StartupTimeline {
    /// Start timing `phase`. Logs nothing — the first `mark` carries the
    /// elapsed time from here.
    pub fn begin(phase: &'static str) -> Self {
        Self::begin_at(phase, Instant::now())
    }

    /// Time recurring lifecycle work without adding it to the cold-start log.
    pub fn begin_runtime(phase: &'static str) -> Self {
        let mut timeline = Self::begin(phase);
        timeline.runtime = true;
        timeline
    }

    fn begin_at(phase: &'static str, now: Instant) -> Self {
        Self {
            phase,
            runtime: false,
            started: now,
            last_mark: now,
            steps: Vec::new(),
        }
    }

    /// Record that `step` just completed. Returns the step's duration.
    pub fn mark(&mut self, step: &'static str) -> Duration {
        self.mark_at(step, Instant::now())
    }

    fn mark_at(&mut self, step: &'static str, now: Instant) -> Duration {
        let step_elapsed = now.duration_since(self.last_mark);
        self.last_mark = now;
        let step_ms = step_elapsed.as_millis() as u64;
        let since_phase_start_ms = now.duration_since(self.started).as_millis() as u64;
        if self.runtime {
            tracing::debug!(
                phase = self.phase,
                step,
                step_ms,
                since_phase_start_ms,
                "coordinator lifecycle timing",
            );
        } else {
            tracing::info!(
                phase = self.phase,
                step,
                step_ms,
                since_phase_start_ms,
                "startup timing",
            );
        }
        self.steps.push(StartupTimingStep {
            name: step.to_owned(),
            step_ms,
            since_phase_start_ms,
        });
        step_elapsed
    }

    /// Snapshot completed steps while a background phase is still running.
    pub fn snapshot(&self) -> StartupTimingLedger {
        StartupTimingLedger {
            phase: self.phase.to_owned(),
            steps: self.steps.clone(),
            total_ms: self.last_mark.duration_since(self.started).as_millis() as u64,
        }
    }

    /// Close the phase, logging its total. Any time since the last `mark`
    /// is attributed to an implicit `finish` step so nothing is dropped.
    pub fn finish(self) -> StartupTimingLedger {
        self.finish_at(Instant::now())
    }

    fn finish_at(self, now: Instant) -> StartupTimingLedger {
        let total = now.duration_since(self.started);
        let total_ms = total.as_millis() as u64;
        if self.runtime {
            tracing::debug!(
                phase = self.phase,
                steps = self.steps.len(),
                trailing_ms = now.duration_since(self.last_mark).as_millis() as u64,
                total_ms,
                "coordinator lifecycle timing: phase complete",
            );
        } else {
            tracing::info!(
                phase = self.phase,
                steps = self.steps.len(),
                trailing_ms = now.duration_since(self.last_mark).as_millis() as u64,
                total_ms,
                "startup timing: phase complete",
            );
        }
        StartupTimingLedger {
            phase: self.phase.to_owned(),
            steps: self.steps,
            total_ms,
        }
    }
}

/// Engine start, held until the first coordinator of this process is reported.
static ENGINE_TO_COORDINATOR: Mutex<Option<StartupTimeline>> = Mutex::new(None);

/// Mark engine start, for [`finish_engine_to_coordinator`].
pub fn begin_engine_to_coordinator() {
    let mut pending = ENGINE_TO_COORDINATOR.lock().unwrap_or_else(PoisonError::into_inner);
    *pending = Some(StartupTimeline::begin("coordinator_launch"));
}

/// Log how long after engine start the coordinator came up: `step` says
/// whether it was launched or a surviving one adopted. Once per process.
pub(crate) fn finish_engine_to_coordinator(step: &'static str) {
    let pending = ENGINE_TO_COORDINATOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(mut timeline) = pending {
        timeline.mark(step);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_measure_from_the_previous_mark_and_finish_reports_total() {
        let t0 = Instant::now();
        let mut timeline = StartupTimeline::begin_at("test", t0);
        let first = timeline.mark_at("first", t0 + Duration::from_millis(30));
        let second = timeline.mark_at("second", t0 + Duration::from_millis(35));
        assert_eq!(first, Duration::from_millis(30));
        assert_eq!(second, Duration::from_millis(5));
        assert_eq!(timeline.steps.len(), 2);
        assert_eq!(timeline.steps[0].name, "first");
        assert_eq!(timeline.steps[0].step_ms, 30);
        assert_eq!(timeline.steps[0].since_phase_start_ms, 30);
        assert_eq!(timeline.steps[1].name, "second");
        assert_eq!(timeline.steps[1].step_ms, 5);
        assert_eq!(timeline.steps[1].since_phase_start_ms, 35);
        let ledger = timeline.finish_at(t0 + Duration::from_millis(40));
        assert_eq!(ledger.phase, "test");
        assert_eq!(ledger.total_ms, 40);
        assert_eq!(ledger.steps.len(), 2);
    }

    #[test]
    fn wall_clock_marks_are_at_least_the_slept_lower_bound() {
        let mut timeline = StartupTimeline::begin("test");
        std::thread::sleep(Duration::from_millis(5));
        let first = timeline.mark("first");
        assert!(first >= Duration::from_millis(5));
        let ledger = timeline.finish();
        assert!(ledger.total_ms >= first.as_millis() as u64);
        assert_eq!(ledger.steps[0].name, "first");
    }
}
