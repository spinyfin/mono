//! Escape confirmation from native generations and prompt admission, never quiet time.

use std::time::Duration;

use super::{approval_watch, home, native_records, pending_input, progress::KiroBinding};
use crate::{BoundaryControl, BoundaryControlOptions, InterruptGesture, InterruptPlan, TurnEndEvidence};
use anyhow::ensure;

pub(super) const PLAN: InterruptPlan = InterruptPlan {
    gesture: InterruptGesture {
        key: "Escape",
        presses: 1,
        press_interval: Duration::ZERO,
    },
    // The terminal evidence took about two seconds to unwind cancellation.
    // Each attempt allows five seconds; none fabricates a Stop on expiry.
    confirm_window: Duration::from_secs(5),
    max_attempts: 3,
    turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
};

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
        pending_input::inspect(&home::control_dir_for_run(&self.run)?, |state| {
            ensure!(
                !state.interrupting && state.permitted.is_none() && self.settled(state.admitted)?,
                "Kiro resume requires all admitted turns to have recorded boundaries"
            );
            Ok(())
        })
    }

    fn settled(&self, admitted: u64) -> anyhow::Result<bool> {
        native_records::read(&self.run, |records, complete| {
            Ok(complete && records.ledger.settled() && self.admissions_consumed(records, admitted))
        })
    }

    fn admitted_turns(&self, records: &native_records::NativeRecords) -> u64 {
        let turns = records.ledger.turns.len() as u64;
        if self.options.attribute_native_turns {
            records.admission.admitted_turns(turns)
        } else {
            turns
        }
    }

    /// Every hook admission has its native turn and no native prompt is
    /// waiting for one. Hook admissions count before their turn_start flushes.
    fn admissions_consumed(&self, records: &native_records::NativeRecords, admitted: u64) -> bool {
        self.admitted_turns(records) == admitted
            && if self.options.attribute_native_turns {
                !records.admission.pending_prompt
            } else {
                !records.pending_user
            }
    }
}

impl BoundaryControl for KiroControl {
    fn verify_boundary(&self) -> anyhow::Result<()> {
        self.binding().verify_boundary()
    }

    fn prepare_failed_turn_retry(&self, pane: &str) -> anyhow::Result<()> {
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
                    complete && self.admissions_consumed(records, state.admitted),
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
                        && self.admitted_turns(records) == state.admitted
                        && records.last_stop_reason.as_deref() == Some("error"),
                    "Kiro throttle retry requires a settled turn that ended in error and no pending admission"
                );
                let orphaned = records.orphaned_prompt().map(str::to_owned);
                let pending = if self.options.attribute_native_turns {
                    records.admission.pending_prompt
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
                let path = control.join(native_records::ORPHANED_PROMPTS);
                home::check_private_entry(&path)?;
                let mut acks = native_records::orphaned_prompt_acks(&self.run)?;
                acks.insert(key);
                boss_engine_utils::atomic_blob::write_blob_atomic_with_mode(&path, &serde_json::to_vec(&acks)?, 0o600)?;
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
            if !self.settled(state.admitted)? {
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
                self.settled(state.admitted)?,
                "Kiro input requires a recorded boundary and no pending admission"
            );
            self.binding().verify_boundary()?;
            pending_input::reserve(state, text);
            Ok(())
        })
    }

    fn revoke_input(&self, text: &str) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            if state.permitted.as_deref() == Some(pending_input::prompt_digest(text).as_str()) {
                state.permitted = None;
                state.deadline_ms = None;
                state.reserved_digest = None;
            }
            Ok(())
        })
    }

    fn check_health(&self) -> anyhow::Result<()> {
        let control = home::control_dir_for_run(&self.run)?;
        if let Some(failure) = approval_watch::load_recorded_failure(&control, &self.run)? {
            return Err(failure.into());
        }
        let turns = native_records::read(&self.run, |records, _| {
            records
                .approvals
                .check(boss_engine_utils::epoch_time::now_epoch_ms() as i64)?;
            Ok(self.admitted_turns(records))
        })?;
        let failure = pending_input::update(&control, |state| {
            if state.stopped || state.interrupting {
                return Ok(None);
            }
            if state.permitted.is_none() && turns >= state.admitted {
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
            Ok(!state.stopped && state.permitted.is_none() && self.settled(state.admitted)?)
        })
    }

    fn begin_interrupt(&self) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.run)?, |state| {
            ensure!(!state.stopped, "Kiro delivery stopped for teardown");
            state.permitted = None;
            state.interrupting = true;
            Ok(())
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
            if !self.settled(state.admitted)? {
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
                    "active turn: {:?}; native turns: {}; ended turns: {}; admitted prompts: {}; admitted native turns: {}; {}; pending user record: {}; transcript complete: {}; turn attribution: {}",
                    records.ledger.active,
                    turns,
                    records.ledger.ended.len(),
                    state.admitted,
                    records.admission.admitted_turns(turns),
                    records.admission.detail(),
                    records.pending_user,
                    complete,
                    if self.options.attribute_native_turns {
                        "on"
                    } else {
                        "off"
                    },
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
