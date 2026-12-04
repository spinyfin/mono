//! Escape confirmation from native generations and prompt admission, never quiet time.

use std::time::Duration;
use std::{collections::BTreeSet, fs};

use super::{
    home, pending_input,
    progress::KiroBinding,
    turn_boundary::{TurnLedger, is_parent_record, record_key},
};
use crate::{BoundaryControl, InterruptGesture, InterruptPlan, TurnEndEvidence};
use anyhow::{Context, ensure};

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

pub(super) struct KiroControl(pub String);

impl KiroControl {
    /// Spawn planning reseals attestations; the launcher must establish fresh
    /// observed model/effort and the held check line before this permit is used.
    pub fn prepare_resume(&self, text: &str) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.0)?, |state| {
            ensure!(
                !state.interrupting && self.settled(state.admitted)?,
                "Kiro resume requires all admitted turns to have recorded boundaries"
            );
            state.stopped = false;
            state.permitted = Some(pending_input::prompt_digest(text));
            Ok(())
        })
    }

    fn records(&self) -> anyhow::Result<(TurnLedger, bool)> {
        let binding = KiroBinding(self.0.clone());
        let (bound, messages) = binding.bound()?.context("Kiro has no bound parent session")?;
        let bytes = match fs::read(messages) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((TurnLedger::default(), true)),
            Err(error) => return Err(error.into()),
        };
        if !bytes.ends_with(b"\n") {
            return Ok((TurnLedger::default(), true));
        }
        let mut ledger = TurnLedger::default();
        let mut seen = BTreeSet::new();
        let mut pending_user = false;
        for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let row: serde_json::Value = serde_json::from_slice(line)?;
            if !is_parent_record(&row, &bound.session_id) || !seen.insert(record_key(&row)) {
                continue;
            }
            let payload = &row["payload"];
            let new_boundary = ledger.observe(payload)?;
            match payload["type"].as_str() {
                Some("user") => pending_user = true,
                Some("turn_start") if new_boundary => pending_user = false,
                _ => {}
            }
        }
        Ok((ledger, pending_user))
    }

    fn settled(&self, admitted: u64) -> anyhow::Result<bool> {
        let (ledger, pending_user) = self.records()?;
        // A hook can already have admitted the next turn while turn_start is
        // still flushing. Count admissions, not just currently visible turns.
        Ok(ledger.settled() && ledger.turns.len() as u64 == admitted && !pending_user)
    }
}

impl BoundaryControl for KiroControl {
    fn verify_boundary(&self) -> anyhow::Result<()> {
        KiroBinding(self.0.clone()).verify_boundary()
    }

    fn input_ready(&self) -> anyhow::Result<bool> {
        let control = home::control_dir_for_run(&self.0)?;
        pending_input::update(&control, |state| {
            if state.stopped || state.interrupting || state.permitted.is_some() {
                return Ok(false);
            }
            if !self.settled(state.admitted)? {
                return Ok(false);
            }
            KiroBinding(self.0.clone()).verify_boundary()?;
            Ok(true)
        })
    }

    fn authorize_input(&self, text: &str) -> anyhow::Result<()> {
        let control = home::control_dir_for_run(&self.0)?;
        pending_input::update(&control, |state| {
            ensure!(
                !state.stopped && !state.interrupting && state.permitted.is_none(),
                "Kiro input delivery is closed or already reserved"
            );
            ensure!(
                self.settled(state.admitted)?,
                "Kiro input requires a recorded boundary and no pending admission"
            );
            KiroBinding(self.0.clone()).verify_boundary()?;
            state.permitted = Some(pending_input::prompt_digest(text));
            Ok(())
        })
    }

    fn begin_interrupt(&self) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.0)?, |state| {
            ensure!(!state.stopped, "Kiro delivery stopped for teardown");
            state.permitted = None;
            state.interrupting = true;
            Ok(())
        })
    }

    fn interrupt_settled(&self) -> anyhow::Result<bool> {
        pending_input::update(&home::control_dir_for_run(&self.0)?, |state| {
            ensure!(
                state.interrupting && !state.stopped,
                "Kiro interrupt is no longer active"
            );
            if !self.settled(state.admitted)? {
                return Ok(false);
            }
            KiroBinding(self.0.clone()).verify_boundary()?;
            Ok(true)
        })
    }

    fn finish_interrupt(&self) -> anyhow::Result<()> {
        ensure!(self.interrupt_settled()?, "Kiro cancellation has not settled");
        pending_input::update(&home::control_dir_for_run(&self.0)?, |state| {
            state.interrupting = false;
            Ok(())
        })
    }

    fn interrupt_generation(&self) -> anyhow::Result<Option<u64>> {
        let (ledger, _) = self.records()?;
        Ok(ledger.active.as_ref().and_then(|turn| ledger.turns.get(turn)).copied())
    }

    fn stop_delivery(&self) -> anyhow::Result<()> {
        pending_input::update(&home::control_dir_for_run(&self.0)?, |state| {
            state.stopped = true;
            state.permitted = None;
            Ok(())
        })
    }
}
