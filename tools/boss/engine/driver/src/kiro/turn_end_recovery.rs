//! Escape confirmation from native generations and prompt admission, never quiet time.

use std::time::Duration;

use super::{approval_watch, home, native_records, pending_input, progress::KiroBinding};
use crate::{BoundaryControl, BoundaryControlOptions, InterruptGesture, InterruptPlan, TurnEndEvidence};
use anyhow::ensure;

pub(super) const PLAN: InterruptPlan = InterruptPlan {
    gesture: Some(InterruptGesture {
        key: "Escape",
        presses: 1,
        press_interval: Duration::ZERO,
    }),
    // The terminal evidence took about two seconds to unwind cancellation.
    // Each attempt allows five seconds; none fabricates a Stop on expiry.
    confirm_window: Duration::from_secs(5),
    max_attempts: 3,
    turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
};

/// Pause between bracketed paste and Return so Kiro's TUI commits the paste
/// rather than absorbing Return as an embedded newline.
const SUBMIT_SETTLE: Duration = Duration::from_millis(200);

/// Parked-write confirmation window per Return retry; three windows remain
/// below the 45-second native prompt-admission deadline.
const PARKED_CONFIRM_WINDOW: Duration = Duration::from_secs(5);

pub(super) struct KiroControl {
    run: String,
    options: BoundaryControlOptions,
}

impl KiroControl {
    pub fn new(run: impl Into<String>) -> Self {
        Self::with_options(run, BoundaryControlOptions::default())
    }

    pub fn with_options(run: impl Into<String>, options: BoundaryControlOptions) -> Self {
        Self {
            run: run.into(),
            options,
        }
    }

    fn binding(&self) -> KiroBinding {
        KiroBinding(self.run.clone())
    }

    pub fn validate_resume(&self) -> anyhow::Result<()> {
        // Resume always attributes native turns, independently of the runtime
        // switch for live boundary checks; only the delivery switch applies.
        let resume = Self::with_options(
            &self.run,
            BoundaryControlOptions {
                attribute_native_turns: true,
                ..self.options
            },
        );
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            ensure!(
                !state.interrupting && state.permitted.is_none() && resume.settled(state)?,
                "Kiro resume requires all admitted turns to have recorded boundaries"
            );
            Ok(())
        })
    }

    fn settled(&self, state: &pending_input::InputAdmission) -> anyhow::Result<bool> {
        native_records::read(&self.run, |records, complete| {
            Ok(complete && records.ledger.settled() && self.admissions_consumed(records, state))
        })
    }

    fn consumed_admissions(
        &self,
        records: &native_records::NativeRecords,
        state: &pending_input::InputAdmission,
    ) -> u64 {
        let turns = records.ledger.turns.len() as u64;
        if !self.options.attribute_native_turns {
            return turns;
        }
        if self.options.kiro_probe_delivery {
            records
                .admission
                .consumed_admissions(state.admitted, &state.admitted_at_bytes)
        } else {
            records.admission.admitted_turns(turns)
        }
    }

    fn has_pending_prompt(&self, records: &native_records::NativeRecords) -> bool {
        if !self.options.attribute_native_turns {
            records.pending_user
        } else if self.options.kiro_probe_delivery {
            records.admission.pending_unstarted_prompt
        } else {
            records.admission.pending_prompt
        }
    }

    /// Every hook admission has its native turn and no native prompt is
    /// waiting for one. Hook admissions count before their turn_start flushes.
    fn admissions_consumed(
        &self,
        records: &native_records::NativeRecords,
        state: &pending_input::InputAdmission,
    ) -> bool {
        self.consumed_admissions(records, state) == state.admitted && !self.has_pending_prompt(records)
    }

    /// Release empty or hook-refused input left by a failed turn only after
    /// every admitted prompt has a settled turn. No admitted input is consumed.
    fn settle_error_prompt(&self, state: &pending_input::InputAdmission) -> anyhow::Result<()> {
        if !self.options.kiro_probe_delivery || state.permitted.is_some() {
            return Ok(());
        }
        let orphaned = native_records::read(&self.run, |records, complete| {
            Ok((complete
                && records.ledger.settled()
                && records.last_stop_reason.as_deref() == Some("error")
                && self.consumed_admissions(records, state) == state.admitted)
                .then(|| records.orphaned_prompt().map(str::to_owned))
                .flatten())
        })?;
        if let Some(key) = orphaned {
            self.acknowledge_error_prompt(key)?;
        }
        Ok(())
    }

    fn acknowledge_error_prompt(&self, key: String) -> anyhow::Result<()> {
        let path = home::control_dir_for_run(&self.run)?.join(native_records::ORPHANED_PROMPTS);
        home::check_private_entry(&path)?;
        let mut acks = native_records::orphaned_prompt_acks(&self.run)?;
        acks.insert(key);
        boss_engine_utils::atomic_blob::write_blob_atomic_with_mode(&path, &serde_json::to_vec(&acks)?, 0o600)?;
        tracing::info!(
            run_id = self.run,
            "Kiro acknowledged unadmitted prompt after error turn end"
        );
        Ok(())
    }
}

impl BoundaryControl for KiroControl {
    fn verify_boundary(&self) -> anyhow::Result<()> {
        self.binding().verify_boundary()
    }

    fn delivery_stopped(&self) -> anyhow::Result<bool> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| Ok(state.stopped))
    }

    fn prepare_input<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        if self.options.kiro_probe_delivery {
            std::borrow::Cow::Owned(super::composer_text::composer_stable(text))
        } else {
            std::borrow::Cow::Borrowed(text)
        }
    }

    fn pane_submit_settle(&self) -> Option<Duration> {
        self.options.kiro_probe_delivery.then_some(SUBMIT_SETTLE)
    }

    fn parked_confirm_timeout(&self) -> Option<Duration> {
        self.options.kiro_probe_delivery.then_some(PARKED_CONFIRM_WINDOW)
    }

    fn interrupt_active(&self) -> anyhow::Result<bool> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| Ok(state.interrupting))
    }

    fn reserved_input_started(&self) -> anyhow::Result<bool> {
        if !self.options.kiro_probe_delivery {
            return Ok(false);
        }
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            if state.stopped
                || state.interrupting
                || state.permitted.is_some()
                || !state
                    .reserved_admission
                    .is_some_and(|expected| state.admitted >= expected)
            {
                return Ok(false);
            }
            native_records::read(&self.run, |records, _| {
                Ok(self.consumed_admissions(records, state) >= state.admitted)
            })
        })
    }

    fn reserved_input_awaiting_turn_start(&self) -> anyhow::Result<bool> {
        if !self.options.kiro_probe_delivery {
            return Ok(false);
        }
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            if state.stopped
                || state.interrupting
                || state.permitted.is_some()
                || !state
                    .reserved_admission
                    .is_some_and(|expected| state.admitted >= expected)
            {
                return Ok(false);
            }
            native_records::read(&self.run, |records, _| {
                Ok(self.consumed_admissions(records, state) < state.admitted)
            })
        })
    }

    fn input_admission_pending(&self) -> anyhow::Result<bool> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            Ok(!state.stopped
                && (state.permitted.is_some()
                    || state
                        .deadline_ms
                        .is_some_and(|deadline| (boss_engine_utils::epoch_time::now_epoch_ms() as i64) < deadline)))
        })
    }

    fn prepare_failed_turn_retry(&self, pane: &str) -> anyhow::Result<()> {
        if self.options.kiro_probe_delivery {
            let settled = pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
                ensure!(
                    !state.stopped && !state.interrupting && state.permitted.is_none(),
                    "Kiro admission fence is closed"
                );
                self.binding().verify_boundary()?;
                self.settle_error_prompt(state)?;
                Ok(self.settled(state)?
                    && native_records::read(&self.run, |records, _| {
                        Ok(records.last_stop_reason.as_deref() == Some("error"))
                    })?)
            })?;
            if settled {
                return Ok(());
            }
        }
        ensure!(
            super::turn_failure::from_pane(pane).is_some(),
            "Kiro failed-turn retry requires refusal and idle prompt"
        );
        let control = home::control_dir_for_run(&self.run)?;
        pending_input::inspect(&control, |state| {
            ensure!(
                !state.stopped && !state.interrupting && state.permitted.is_none(),
                "Kiro admission fence is closed"
            );
            self.binding().verify_boundary()?;
            let active = native_records::read(&self.run, |records, complete| {
                ensure!(
                    complete && self.admissions_consumed(records, state),
                    "Kiro failed-turn retry has pending admission or incomplete native records"
                );
                Ok(records.ledger.active.clone())
            })?;
            if let Some(active) = active {
                let path = control.join("credit-refused-turns.json");
                home::check_private_entry(&path)?;
                let mut refused: std::collections::BTreeSet<String> = match std::fs::read(&path) {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
                    Err(error) => return Err(error.into()),
                };
                refused.insert(active);
                boss_engine_utils::atomic_blob::write_blob_atomic_with_mode(
                    &path,
                    &serde_json::to_vec(&refused)?,
                    0o600,
                )?;
            }
            Ok(())
        })
    }

    fn prepare_throttled_turn_retry(&self) -> anyhow::Result<()> {
        let control = home::control_dir_for_run(&self.run)?;
        pending_input::inspect(&control, |state| {
            ensure!(
                !state.stopped && !state.interrupting && state.permitted.is_none(),
                "Kiro admission fence is closed"
            );
            self.binding().verify_boundary()?;
            let orphaned = native_records::read(&self.run, |records, complete| {
                // Every hook admission has a settled native turn, so the
                // trailing user record was never admitted as a prompt.
                ensure!(
                    complete
                        && records.ledger.settled()
                        && self.consumed_admissions(records, state) == state.admitted
                        && records.last_stop_reason.as_deref() == Some("error"),
                    "Kiro throttle retry requires a settled turn that ended in error and no pending admission"
                );
                let orphaned = records.orphaned_prompt().map(str::to_owned);
                let pending = if self.options.attribute_native_turns {
                    self.has_pending_prompt(records)
                } else {
                    records.pending_user && orphaned.is_none()
                };
                ensure!(
                    !pending,
                    "Kiro throttle retry found a pending prompt that is not an empty placeholder"
                );
                Ok(orphaned)
            })?;
            if let Some(key) = orphaned {
                self.acknowledge_error_prompt(key)?;
            }
            Ok(())
        })
    }

    fn input_ready(&self) -> anyhow::Result<bool> {
        let control = home::control_dir_for_run(&self.run)?;
        pending_input::inspect(&control, |state| {
            if state.stopped || state.interrupting || state.permitted.is_some() {
                return Ok(false);
            }
            if !self.settled(state)? {
                return Ok(false);
            }
            self.binding().verify_boundary()?;
            Ok(true)
        })
    }

    fn authorize_input(&self, text: &str) -> anyhow::Result<()> {
        ensure!(!text.contains('\0'), "Kiro prompt contains a NUL byte");
        let control = home::control_dir_for_run(&self.run)?;
        pending_input::update(&control, |state| {
            ensure!(
                !state.stopped && !state.interrupting && state.permitted.is_none(),
                "Kiro input delivery is closed or already reserved"
            );
            ensure!(
                self.settled(state)?,
                "Kiro input requires a recorded boundary and no pending admission"
            );
            self.binding().verify_boundary()?;
            pending_input::reserve_with_composer(state, text, self.options.kiro_probe_delivery);
            Ok(())
        })
    }

    fn revoke_input(&self, text: &str) -> anyhow::Result<()> {
        let expected = pending_input::prompt_digest_with_composer(text, self.options.kiro_probe_delivery);
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            if state.permitted.as_deref() == Some(expected.as_str()) {
                state.permitted = None;
                state.deadline_ms = None;
                state.reserved_digest = None;
                state.reserved_admission = None;
            }
            Ok(())
        })
    }

    fn check_health(&self) -> anyhow::Result<()> {
        let control = home::control_dir_for_run(&self.run)?;
        if let Some(failure) = approval_watch::load_recorded_failure(&control, &self.run)? {
            return Err(failure.into());
        }
        let failure = pending_input::update(&control, |state| {
            let consumed = native_records::read(&self.run, |records, _| {
                records
                    .approvals
                    .check(boss_engine_utils::epoch_time::now_epoch_ms() as i64)?;
                Ok(self.consumed_admissions(records, state))
            })?;
            if state.stopped || state.interrupting {
                return Ok(None);
            }
            if state.permitted.is_none() && consumed >= state.admitted {
                state.deadline_ms = None;
                state.reserved_digest = None;
            }
            if state
                .deadline_ms
                .is_some_and(|d| boss_engine_utils::epoch_time::now_epoch_ms() as i64 >= d)
            {
                let detail = format!(
                    "Kiro prompt admission failed for digest {}: no native turn_start within 45 seconds",
                    state.reserved_digest.as_deref().unwrap_or("unknown")
                );
                state.stopped = true;
                state.permitted = None;
                return Ok(Some(detail));
            }
            Ok(None)
        })?;
        if let Some(failure) = failure {
            anyhow::bail!(failure)
        }
        Ok(())
    }

    fn completion_generation(&self) -> anyhow::Result<Option<u64>> {
        native_records::read(&self.run, |records, _| Ok(Some(records.ledger.turns.len() as u64)))
    }

    fn completion_ready(&self) -> anyhow::Result<bool> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            Ok(!state.stopped && state.permitted.is_none() && self.settled(state)?)
        })
    }

    fn begin_interrupt(&self) -> anyhow::Result<bool> {
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            ensure!(!state.stopped, "Kiro delivery stopped for teardown");
            let revoked = state.permitted.is_some() && state.reserved_admission.is_some();
            state.permitted = None;
            state.reserved_admission = None;
            state.interrupting = true;
            Ok(revoked)
        })
    }

    fn abort_interrupt(&self) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            state.interrupting = false;
            Ok(())
        })
    }

    fn interrupt_settled(&self) -> anyhow::Result<bool> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            ensure!(
                state.interrupting && !state.stopped,
                "Kiro interrupt is no longer active"
            );
            self.settle_error_prompt(state)?;
            if !self.settled(state)? {
                return Ok(false);
            }
            self.binding().verify_boundary()?;
            Ok(true)
        })
    }

    fn finish_interrupt(&self) -> anyhow::Result<()> {
        ensure!(self.interrupt_settled()?, "Kiro cancellation has not settled");
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            state.interrupting = false;
            Ok(())
        })
    }

    fn interrupt_generation(&self) -> anyhow::Result<Option<u64>> {
        native_records::read(&self.run, |records, _| {
            Ok(records
                .ledger
                .active
                .as_ref()
                .and_then(|turn| records.ledger.turns.get(turn))
                .copied())
        })
    }

    fn unsettled_detail(&self) -> anyhow::Result<String> {
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            native_records::read(&self.run, |records, complete| {
                let turns = records.ledger.turns.len() as u64;
                // Enough to explain any mismatch between the hook's admission
                // count and the native turns without reading the transcript.
                Ok(format!(
                    "active turn: {:?}; native turns: {}; ended turns: {}; admitted prompts: {}; consumed admissions: {}; recorded admission offsets: {}; admitted native turns: {}; {}; pending user record: {}; transcript complete: {}; turn attribution: {}; probe delivery: {}",
                    records.ledger.active,
                    turns,
                    records.ledger.ended.len(),
                    state.admitted,
                    self.consumed_admissions(records, state),
                    state.admitted_at_bytes.len(),
                    records.admission.admitted_turns(turns),
                    records.admission.detail(),
                    records.pending_user,
                    complete,
                    if self.options.attribute_native_turns {
                        "on"
                    } else {
                        "off"
                    },
                    if self.options.kiro_probe_delivery { "on" } else { "off" },
                ))
            })
        })
    }

    fn stop_delivery(&self) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            state.stopped = true;
            state.permitted = None;
            Ok(())
        })?;
        native_records::forget(&self.run);
        Ok(())
    }
}

#[cfg(test)]
#[path = "refused_prompt_recovery_tests.rs"]
mod refused_prompt_recovery_tests;
