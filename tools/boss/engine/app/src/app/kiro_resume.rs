//! One verified delivery path for Kiro network and throttle recovery.

use super::*;
use anyhow::{Context, ensure};
use boss_engine_driver::{BoundaryControl, kiro::turn_failure};
use boss_engine_runtime::transient_recovery::WorkerNudger;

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
    ) -> anyhow::Result<()> {
        let control = self
            .boundary_control_for_run(run)
            .context("no native boundary control")?;
        let key = format!("kiro_pending_resume.{run}");
        // Survive a restart after paste but before confirmation/cleanup. Never
        // append another retry to an outstanding engine-owned composer.
        if let Some(raw) = self.work_db.get_metadata(&key)? {
            let pending: PendingResume = serde_json::from_str(&raw)?;
            if started(control.as_ref(), pending.generation)? {
                self.work_db.delete_metadata(&key)?;
                return Ok(());
            }
            self.clear_kiro_resume(run, control.as_ref(), &pending.text).await?;
            self.work_db.delete_metadata(&key)?;
        }
        if !control.input_ready()? {
            let mut pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
            if !skip_interrupt && turn_failure::from_pane(&pane).is_none() {
                self.interrupt_worker_pane(run).await?;
                pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
            }
            if !control.input_ready()? {
                control.prepare_failed_turn_retry(&pane)?;
            }
        }
        // Recovery must never submit or overwrite an owner's draft.
        let pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
        ensure!(
            turn_failure::composer_input(&pane).as_deref() == Some(""),
            "Kiro composer is not empty and idle; no retry text written"
        );
        let pending = PendingResume {
            text,
            generation: control.completion_generation()?.context("no native generation")?,
        };
        ensure!(
            !pending.text.contains(['\n', '\r']),
            "recovery prompt must be a single line"
        );
        let slot = self.worker_registry.slot_for_run(run).context("no worker slot")?;
        self.work_db.set_metadata(&key, &serde_json::to_string(&pending)?)?;
        // Do not use nudge_worker: it may queue behind a missing Stop, or
        // return success for a pane echo without a native turn starting.
        let sent = self.send_pane_text_checked(run, slot, &pending.text).await;
        let wrote = sent.is_ok();
        let delivery = match sent {
            Ok(()) => self.confirm_kiro_resume(run, control.as_ref(), &pending).await,
            Err(error) => Err(anyhow::anyhow!("Kiro retry write failed: {error:?}")),
        };
        if delivery.is_ok() || started(control.as_ref(), pending.generation)? {
            self.work_db.delete_metadata(&key)?;
            tracing::info!(
                run_id = run,
                generation = pending.generation + 1,
                "Kiro recovery verified a new native turn"
            );
            return Ok(());
        }
        if !wrote {
            // authorize_input / dialog / liveness refused before keys. The
            // write path already revoked any reservation it created.
            self.work_db.delete_metadata(&key)?;
            return delivery.context("retry write refused before keys were sent");
        }
        // Revoke before a late Return can admit this prompt while cleanup is
        // in flight. Keep the durable record on cleanup failure so neither a
        // restart nor another retry forgets the unsubmitted engine text.
        if let Err(cleanup) = self.clear_kiro_resume(run, control.as_ref(), &pending.text).await {
            return Err(anyhow::anyhow!(
                "{}; cleanup also failed: {cleanup:#}",
                delivery
                    .as_ref()
                    .err()
                    .map(|error| format!("{error:#}"))
                    .unwrap_or_default()
            ));
        }
        self.work_db.delete_metadata(&key)?;
        delivery.context("retry unconfirmed; engine retry text cleared")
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

    async fn clear_kiro_resume(&self, run: &str, control: &dyn BoundaryControl, text: &str) -> anyhow::Result<()> {
        control.revoke_input(text)?;
        let pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
        let input = turn_failure::composer_input(&pane).context("cannot confirm idle composer for retry cleanup")?;
        if input.is_empty() {
            return Ok(());
        }
        ensure!(
            compact(text).starts_with(&compact(&input)),
            "composer contains a different draft; retry cleanup refused"
        );
        let identity = self
            .work_db
            .tmux_identity_for_execution(run)?
            .context("no recorded tmux identity")?;
        let tmux = self.tmux_for_pane_delivery(run)?;
        let token = boss_engine_runtime::tmux_adoption::session_spawn_token(&tmux, &identity.session_name).await?;
        ensure!(
            token.as_deref() == Some(identity.spawn_token.as_str()),
            "worker session token changed"
        );
        let tmux = self.guard_pane_input(run, tmux)?;
        self.leave_pane_modes_before_keys(run, &tmux, &identity.session_name)
            .await?;
        // Recovery prompts are single-line. End + kill-to-start clears a
        // partially written prompt too, without sending a cancellation.
        tmux.send_key(&identity.session_name, "C-e").await?;
        tmux.send_key(&identity.session_name, "C-u").await?;
        let deadline = tokio::time::Instant::now() + CONFIRM_WINDOW;
        loop {
            let pane = self.capture_worker(run).await.map_err(anyhow::Error::msg)?;
            if turn_failure::composer_input(&pane).as_deref() == Some("") {
                break;
            }
            ensure!(
                tokio::time::Instant::now() < deadline,
                "retry cleanup was sent but the composer is not confirmed empty"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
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
