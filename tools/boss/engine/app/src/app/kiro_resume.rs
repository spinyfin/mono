//! One verified delivery path for Kiro network and throttle recovery.

use super::*;
use anyhow::Context;
use boss_engine_driver::{BoundaryControl, kiro::turn_failure};
use boss_engine_runtime::transient_recovery::{ResumeTurnError, WorkerNudger};

// Three windows remain below the native 45-second admission deadline.
const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
const RETURN_RETRIES: usize = 2;

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingResume {
    text: String,
    generation: u64,
}

impl ServerState {
    pub(super) async fn settle_pending_kiro_resume(&self, run: &str) -> anyhow::Result<()> {
        let key = format!("kiro_pending_resume.{run}");
        if let Some(raw) = self.work_db.get_metadata(&key)? {
            let pending: PendingResume = serde_json::from_str(&raw)?;
            let control = self
                .boundary_control_for_run(run)
                .context("no native boundary control")?;
            if !started(control.as_ref(), pending.generation)? {
                self.clear_kiro_resume(run, control.as_ref(), &pending.text).await?;
            }
            self.work_db.delete_metadata(&key)?;
        }
        Ok(())
    }

    pub(super) async fn resume_kiro_turn_verified(
        &self,
        run: &str,
        text: String,
        skip_interrupt: bool,
    ) -> Result<(), ResumeTurnError> {
        let control = self
            .boundary_control_for_run(run)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no native boundary control".into()))?;
        let key = format!("kiro_pending_resume.{run}");
        // Survive a restart after paste but before confirmation/cleanup. Never
        // append another retry to an outstanding engine-owned composer.
        if let Some(raw) = self.work_db.get_metadata(&key).map_err(resumable)? {
            let pending: PendingResume = serde_json::from_str(&raw).map_err(resumable)?;
            if started(control.as_ref(), pending.generation).map_err(resumable)? {
                self.work_db.delete_metadata(&key).map_err(resumable)?;
                return Ok(());
            }
            self.clear_kiro_resume(run, control.as_ref(), &pending.text).await?;
            self.work_db.delete_metadata(&key).map_err(resumable)?;
        }
        if !control.input_ready().map_err(resumable)? {
            let mut pane = self.capture_worker_for_resume(run).await?;
            if !skip_interrupt && turn_failure::from_pane(&pane).is_none() {
                self.interrupt_worker_pane(run).await.map_err(resumable)?;
                pane = self.capture_worker_for_resume(run).await?;
            }
            if !control.input_ready().map_err(resumable)? {
                control.prepare_failed_turn_retry(&pane).map_err(resumable)?;
            }
        }
        // Recovery must never submit or overwrite an owner's draft.
        let pane = self.capture_worker_for_resume(run).await?;
        if turn_failure::composer_input(&pane).as_deref() != Some("") {
            return Err(ResumeTurnError::Resumable(
                "Kiro composer is not empty and idle; no retry text written".into(),
            ));
        }
        let generation = control
            .completion_generation()
            .map_err(resumable)?
            .ok_or_else(|| ResumeTurnError::Resumable("no native generation".into()))?;
        let pending = PendingResume { text, generation };
        if pending.text.contains(['\n', '\r']) {
            return Err(ResumeTurnError::Resumable(
                "recovery prompt must be a single line".into(),
            ));
        }
        let slot = self
            .worker_registry
            .slot_for_run(run)
            .ok_or_else(|| ResumeTurnError::WorkerLost("no worker slot".into()))?;
        if let Some(reason) = self.worker_loss_reason(run) {
            return Err(ResumeTurnError::WorkerLost(reason.into()));
        }
        let encoded = serde_json::to_string(&pending).map_err(resumable)?;
        self.work_db.set_metadata(&key, &encoded).map_err(resumable)?;
        // Do not use nudge_worker: it may queue behind a missing Stop, or
        // return success for a pane echo without a native turn starting.
        let delivery = match self.send_pane_text_checked(run, slot, &pending.text).await {
            Ok(()) => self.confirm_kiro_resume(run, control.as_ref(), &pending).await,
            Err(PaneSendFailure::DriverExited {
                expected_driver_binary,
                observed_process,
            }) => {
                let _ = self.work_db.delete_metadata(&key);
                return Err(ResumeTurnError::WorkerLost(format!(
                    "Kiro retry write failed: driver {expected_driver_binary} exited (observed: {observed_process:?})"
                )));
            }
            Err(error) => {
                if let Some(reason) = self.worker_loss_reason(run) {
                    let _ = self.work_db.delete_metadata(&key);
                    return Err(ResumeTurnError::WorkerLost(format!(
                        "Kiro retry write failed ({reason}): {error:?}"
                    )));
                }
                Err(anyhow::anyhow!("Kiro retry write failed: {error:?}"))
            }
        };
        if delivery.is_ok() || started(control.as_ref(), pending.generation).map_err(resumable)? {
            self.work_db.delete_metadata(&key).map_err(resumable)?;
            tracing::info!(
                run_id = run,
                generation = pending.generation + 1,
                "Kiro recovery verified a new native turn"
            );
            return Ok(());
        }
        let delivery_error = delivery.err().map(|error| format!("{error:#}")).unwrap_or_default();
        // Revoke before a late Return can admit this prompt while cleanup is
        // in flight. Run cleanup on write errors too because send_pane_text_checked
        // can fail after typing text (e.g. on a later chunk or Return);
        // clear_kiro_resume is a no-op for an empty composer and refuses any
        // foreign draft. Keep the durable record on resumable cleanup failure so
        // neither a restart nor another retry forgets the unsubmitted engine text.
        match self.clear_kiro_resume(run, control.as_ref(), &pending.text).await {
            Ok(()) => {
                self.work_db.delete_metadata(&key).map_err(resumable)?;
                Err(ResumeTurnError::Resumable(format!(
                    "retry unconfirmed; engine retry text cleared: {delivery_error}"
                )))
            }
            Err(ResumeTurnError::WorkerLost(loss)) => {
                let _ = self.work_db.delete_metadata(&key);
                Err(ResumeTurnError::WorkerLost(format!(
                    "{delivery_error}; cleanup found worker lost: {loss}"
                )))
            }
            Err(ResumeTurnError::Resumable(cleanup)) => Err(ResumeTurnError::Resumable(format!(
                "{delivery_error}; cleanup also failed: {cleanup}"
            ))),
        }
    }

    fn worker_loss_reason(&self, run: &str) -> Option<&'static str> {
        if self.worker_registry.slot_for_run(run).is_none() {
            return Some("no worker slot");
        }
        if self
            .worker_registry
            .pane_for_run(run)
            .and_then(|pane| pane.tmux_session_name)
            .filter(|name| !name.is_empty())
            .is_none()
        {
            return Some("no local worker pane");
        }
        if matches!(self.work_db.tmux_identity_for_execution(run), Ok(None)) {
            return Some("no durable tmux identity recorded for run");
        }
        if matches!(self.work_db.get_execution(run), Ok(execution) if execution.status.is_terminal()) {
            return Some("execution is terminal");
        }
        None
    }

    async fn capture_worker_for_resume(&self, run: &str) -> Result<String, ResumeTurnError> {
        if self
            .worker_registry
            .pane_for_run(run)
            .and_then(|pane| pane.tmux_session_name)
            .filter(|name| !name.is_empty())
            .is_none()
        {
            return Err(ResumeTurnError::WorkerLost("no local worker pane".into()));
        }
        self.capture_worker(run).await.map_err(ResumeTurnError::Resumable)
    }

    async fn confirm_kiro_resume(
        &self,
        run: &str,
        control: &dyn BoundaryControl,
        pending: &PendingResume,
    ) -> anyhow::Result<()> {
        for attempt in 0..=RETURN_RETRIES {
            let deadline = tokio::time::Instant::now() + CONFIRM_WINDOW;
            loop {
                if started(control, pending.generation)? {
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if attempt == RETURN_RETRIES {
                break;
            }
            let pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
            if turn_failure::composer_input(&pane).is_some_and(|input| compact(&input) == compact(&pending.text)) {
                self.resubmit_prompt_if(run, || !started(control, pending.generation).unwrap_or(true))
                    .await?;
            }
        }
        anyhow::bail!("no new native turn after bounded submission retries")
    }

    async fn clear_kiro_resume(
        &self,
        run: &str,
        control: &dyn BoundaryControl,
        text: &str,
    ) -> Result<(), ResumeTurnError> {
        control.revoke_input(text).map_err(resumable)?;
        let pane = self.capture_worker_for_resume(run).await?;
        let input = turn_failure::composer_input(&pane)
            .ok_or_else(|| ResumeTurnError::Resumable("cannot confirm idle composer for retry cleanup".into()))?;
        if input.is_empty() {
            return Ok(());
        }
        if !compact(text).starts_with(&compact(&input)) {
            return Err(ResumeTurnError::Resumable(
                "composer contains a different draft; retry cleanup refused".into(),
            ));
        }
        let identity = self
            .work_db
            .tmux_identity_for_execution(run)
            .map_err(resumable)?
            .ok_or_else(|| ResumeTurnError::WorkerLost("no durable tmux identity recorded for run".into()))?;
        let tmux = self.tmux_for_pane_delivery(run).map_err(resumable)?;
        let token = boss_engine_runtime::tmux_adoption::session_spawn_token(&tmux, &identity.session_name)
            .await
            .map_err(resumable)?;
        if token.as_deref() != Some(identity.spawn_token.as_str()) {
            return Err(ResumeTurnError::WorkerLost("worker session token changed".into()));
        }
        let tmux = self.guard_pane_input(run, tmux).map_err(resumable)?;
        self.leave_pane_modes_before_keys(run, &tmux, &identity.session_name)
            .await
            .map_err(resumable)?;
        // Recovery prompts are single-line. End + kill-to-start clears a
        // partially written prompt too, without sending a cancellation.
        tmux.send_key(&identity.session_name, "C-e").await.map_err(resumable)?;
        tmux.send_key(&identity.session_name, "C-u").await.map_err(resumable)?;
        let deadline = tokio::time::Instant::now() + CONFIRM_WINDOW;
        loop {
            let pane = self.capture_worker_for_resume(run).await?;
            if turn_failure::composer_input(&pane).as_deref() == Some("") {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ResumeTurnError::Resumable(
                    "retry cleanup was sent but the composer is not confirmed empty".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
}

fn resumable(error: impl Into<anyhow::Error>) -> ResumeTurnError {
    ResumeTurnError::Resumable(format!("{:#}", error.into()))
}

fn started(control: &dyn BoundaryControl, generation: u64) -> anyhow::Result<bool> {
    Ok(control
        .completion_generation()?
        .is_some_and(|current| current > generation))
}

// Terminal soft wrapping can split a word. Whitespace-insensitive comparison
// identifies only the persisted engine prompt, never an arbitrary owner draft.
fn compact(text: &str) -> String {
    text.chars().filter(|character| !character.is_whitespace()).collect()
}
