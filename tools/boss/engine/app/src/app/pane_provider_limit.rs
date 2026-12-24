//! Detect visible provider usage-limit dialogs on a live worker pane and
//! requeue the execution through the shared provider-limit path.

use super::probes::ProbeOrigin;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderLimitDialogOutcome {
    /// Execution was requeued to run again.
    Requeued,
    /// Execution stopped terminally on the provider limit (for example, a
    /// progression run failed or the retry budget was exhausted).
    Stopped,
    /// Requeue hit a DB error, so the execution remains live for retry.
    RequeueFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLimitDialogOnScreen {
    pub driver: String,
    pub provider_message: String,
    pub outcome: ProviderLimitDialogOutcome,
}

impl ProviderLimitDialogOnScreen {
    pub const PREFIX: &'static str = "ProviderLimitDialogOnScreen:";
    const REQUEUE_FAILED_TEXT: &'static str = "execution requeue failed";

    pub fn is_provider_limit_detail(detail: &str) -> bool {
        detail.contains(Self::PREFIX)
    }

    pub fn is_requeue_failed_detail(detail: &str) -> bool {
        Self::is_provider_limit_detail(detail) && detail.contains(Self::REQUEUE_FAILED_TEXT)
    }

    pub fn requeue_failed(&self) -> bool {
        self.outcome == ProviderLimitDialogOutcome::RequeueFailed
    }
}

impl std::fmt::Display for ProviderLimitDialogOnScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = match self.outcome {
            ProviderLimitDialogOutcome::Requeued => "execution requeued",
            ProviderLimitDialogOutcome::Stopped => "execution stopped on a provider limit",
            ProviderLimitDialogOutcome::RequeueFailed => Self::REQUEUE_FAILED_TEXT,
        };
        write!(
            f,
            "{} pane input refused because {} is stopped on a provider usage-limit dialog ({}); {outcome}",
            Self::PREFIX,
            self.driver,
            self.provider_message,
        )
    }
}

impl std::error::Error for ProviderLimitDialogOnScreen {}

enum ProviderLimitRequeueAttempt {
    Skipped,
    Handled { driver_slug: String, requeued: bool },
    Failed { driver_slug: String },
}

impl ServerState {
    fn driver_slug_for_pane_limit(&self, run_id: &str, driver: &dyn boss_engine_driver::AgentDriver) -> String {
        self.work_db
            .launched_driver_slug(run_id)
            .ok()
            .flatten()
            .filter(|slug| !slug.trim().is_empty())
            .unwrap_or_else(|| driver.descriptor().name.to_owned())
    }

    /// Settle pending and in-flight engine-originated probes
    /// ([`ProbeOrigin::is_engine_originated`], i.e. everything except
    /// `Requested`: `AutoNudge`, `HungWait`, `Declaration`, `WaitResume`,
    /// `ProjectPlanReview`, and `TaskUpdate`) as `Dropped` right before
    /// tearing down a provider-limited run so `release_worker_pane` does not
    /// file spurious undelivered-probe attention items.
    pub(super) fn drop_engine_probes_for_provider_limit(&self, run_id: &str, detail: &str) {
        self.drain_pending_probes_matching(run_id, ProbeDeliveryState::Dropped, detail, |probe| {
            probe.origin.is_engine_originated()
        });
        if let Some(in_flight_id) = self.in_flight_probe_id(run_id)
            && self
                .probe_record(&in_flight_id)
                .is_some_and(|record| record.origin.is_engine_originated())
        {
            self.take_in_flight_probe_if(run_id, &in_flight_id, |_| true);
            self.set_probe_lifecycle_detail(&in_flight_id, ProbeDeliveryState::Dropped, Some(detail.to_owned()));
        }
    }

    async fn attempt_provider_limit_requeue(
        &self,
        run_id: &str,
        driver: &dyn boss_engine_driver::AgentDriver,
        signal: boss_engine_driver::ProviderLimitSignal,
        now: i64,
        trigger: &str,
    ) -> ProviderLimitRequeueAttempt {
        let driver_slug = self.driver_slug_for_pane_limit(run_id, driver);
        if self
            .work_db
            .provider_limit_suppressed(&driver_slug, &signal)
            .unwrap_or(false)
        {
            return ProviderLimitRequeueAttempt::Skipped;
        }
        let provider_message = signal.provider_message.clone();
        match self
            .completion_handler
            .try_requeue_live_provider_limited(run_id, &driver_slug, signal, now)
            .await
        {
            None => ProviderLimitRequeueAttempt::Skipped,
            Some(boss_engine_completion::StopOutcome::DbError) => {
                tracing::error!(
                    run_id,
                    driver = %driver_slug,
                    provider_message = %provider_message,
                    trigger,
                    "failed to requeue provider-limited execution; keeping probes pending for retry",
                );
                ProviderLimitRequeueAttempt::Failed { driver_slug }
            }
            Some(boss_engine_completion::StopOutcome::AlreadyTerminal) => {
                tracing::debug!(
                    run_id,
                    driver = %driver_slug,
                    provider_message = %provider_message,
                    trigger,
                    "execution already terminal before provider-limit requeue",
                );
                ProviderLimitRequeueAttempt::Skipped
            }
            Some(outcome) => {
                let requeued = matches!(
                    outcome,
                    boss_engine_completion::StopOutcome::ProviderLimitRequeued { .. }
                );
                if requeued {
                    tracing::warn!(
                        run_id,
                        driver = %driver_slug,
                        provider_message = %provider_message,
                        trigger,
                        ?outcome,
                        "classified run as stopped by a provider limit and requeued",
                    );
                } else {
                    tracing::warn!(
                        run_id,
                        driver = %driver_slug,
                        provider_message = %provider_message,
                        trigger,
                        ?outcome,
                        "classified run as stopped by a provider limit (not requeued)",
                    );
                }
                ProviderLimitRequeueAttempt::Handled { driver_slug, requeued }
            }
        }
    }

    pub(super) async fn settle_provider_limited_probe(
        &self,
        run_id: &str,
        probe_id: &str,
        detail: String,
    ) -> ProbeDeliveryState {
        if self.probe_lifecycle_state(probe_id) == Some(ProbeDeliveryState::Dropped) {
            return ProbeDeliveryState::Dropped;
        }
        self.take_in_flight_probe_if(run_id, probe_id, |_| true);
        let is_requested = self
            .probe_record(probe_id)
            .is_some_and(|record| record.origin == ProbeOrigin::Requested);
        if is_requested {
            self.set_probe_lifecycle_detail(probe_id, ProbeDeliveryState::Abandoned, Some(detail.clone()));
            self.surface_undelivered_probe(run_id, probe_id, ProbeDeliveryState::Abandoned, &detail)
                .await;
            ProbeDeliveryState::Abandoned
        } else {
            self.set_probe_lifecycle_detail(probe_id, ProbeDeliveryState::Dropped, Some(detail));
            ProbeDeliveryState::Dropped
        }
    }

    /// When `pane_text` shows an active provider quota-exhaustion dialog for
    /// `driver`, requeue `run_id` through
    /// [`boss_engine_completion::WorkerCompletionHandler::try_requeue_live_provider_limited`]
    /// and refuse pane input.
    pub(super) async fn requeue_for_pane_provider_limit(
        &self,
        run_id: &str,
        driver: &dyn boss_engine_driver::AgentDriver,
        pane_text: &str,
    ) -> Option<ProviderLimitDialogOnScreen> {
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
            || self.execution_is_terminal(run_id)
        {
            return None;
        }
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let signal = driver.extract_pane_provider_limit(pane_text, now)?;
        if signal.worker_error_class(now) != boss_engine_driver::WorkerErrorClass::QuotaExhausted {
            return None;
        }
        let provider_message = signal.provider_message.clone();
        match self
            .attempt_provider_limit_requeue(run_id, driver, signal, now, "pane usage-limit dialog")
            .await
        {
            ProviderLimitRequeueAttempt::Skipped => None,
            ProviderLimitRequeueAttempt::Handled { driver_slug, requeued } => Some(ProviderLimitDialogOnScreen {
                driver: driver_slug,
                provider_message,
                outcome: if requeued {
                    ProviderLimitDialogOutcome::Requeued
                } else {
                    ProviderLimitDialogOutcome::Stopped
                },
            }),
            ProviderLimitRequeueAttempt::Failed { driver_slug } => Some(ProviderLimitDialogOnScreen {
                driver: driver_slug,
                provider_message,
                outcome: ProviderLimitDialogOutcome::RequeueFailed,
            }),
        }
    }

    /// Pre-keystroke guard for drivers whose usage-limit dialog stays live in
    /// the terminal rather than exiting (`AgentDriver::checks_pane_for_provider_limit`).
    pub(super) async fn guard_pane_provider_limit(
        &self,
        run_id: &str,
        driver: &dyn boss_engine_driver::AgentDriver,
        tmux: &boss_tmux::Tmux,
        session_name: &str,
    ) -> anyhow::Result<()> {
        if !driver.checks_pane_for_provider_limit()
            || !self
                .feature_flags
                .is_enabled(boss_feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
        {
            return Ok(());
        }
        let Ok(captured) = tmux.capture_pane(session_name).await else {
            return Ok(());
        };
        if let Some(dialog) = self.requeue_for_pane_provider_limit(run_id, driver, &captured).await {
            return Err(anyhow::Error::new(dialog));
        }
        Ok(())
    }

    /// Requeue a live Grok worker immediately when its `StopFailure` hook
    /// reports account quota exhaustion (either directly in `errorDetails` or
    /// corroborated by the visible usage-limit dialog in its local pane).
    pub(super) async fn requeue_on_grok_stop_failure_if_provider_limited(
        &self,
        incoming: &boss_engine_runtime::events_socket::IncomingHookEvent,
    ) -> bool {
        let boss_protocol::WorkerEvent::Notification { message, .. } = &incoming.event else {
            return false;
        };
        let Some(failure_text) = message.strip_prefix(boss_engine_driver::grok::GROK_STOP_FAILURE_NOTIFICATION_PREFIX)
        else {
            return false;
        };
        let Some(run_id) = incoming.run_id.as_deref() else {
            return false;
        };
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::PROVIDER_LIMIT_PANE_AND_NUDGE_REQUEUE_FLAG)
            || self.execution_is_terminal(run_id)
        {
            return false;
        }
        let Ok(driver) = self.pane_input_driver(run_id) else {
            return false;
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let hook_signal = driver
            .extract_provider_limit(failure_text, now)
            .filter(|signal| signal.worker_error_class(now) == boss_engine_driver::WorkerErrorClass::QuotaExhausted);
        let signal = match hook_signal {
            Some(signal) => signal,
            None if driver.checks_pane_for_provider_limit() => {
                let Some((tmux, session_name)) = self.pane_capture_target(run_id) else {
                    return false;
                };
                let Ok(captured) = tmux.capture_pane(&session_name).await else {
                    return false;
                };
                match driver.extract_pane_provider_limit(&captured, now).filter(|signal| {
                    signal.worker_error_class(now) == boss_engine_driver::WorkerErrorClass::QuotaExhausted
                }) {
                    Some(signal) => signal,
                    None => return false,
                }
            }
            None => return false,
        };
        matches!(
            self.attempt_provider_limit_requeue(run_id, driver.as_ref(), signal, now, "Grok StopFailure hook")
                .await,
            ProviderLimitRequeueAttempt::Handled { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::test_server_state;
    use boss_engine_driver::{AgentDriver, GrokDriver};

    const WEEKLY_LIMIT_PANE: &str = "\
        Worked for 12m\n\
        ╭──────────────────────────────────────────────╮\n\
        │ You hit your weekly limit                    │\n\
        │ 1 (●) Buy more credits                       │\n\
        │ 2 (○) Try again                              │\n\
        ╰──────────────────────────────────────────────╯\n\
        Shift+Tab:mode  │  Ctrl+.:shortcuts\n";

    #[tokio::test]
    async fn db_error_reports_requeue_failure_keeps_probes_and_lets_stop_failure_continue() {
        let (state, _dir) = test_server_state();
        let missing_run_id = "exec-missing-for-db-error";
        let grok = GrokDriver::default();
        let probe_id = state.queue_engine_probe(
            missing_run_id.to_owned(),
            "wait check".to_owned(),
            ProbeOrigin::HungWait,
        );

        // Pane dialog path: still refuses input, reports failure truthfully,
        // and leaves the pending probe queued for retry.
        let dialog = state
            .requeue_for_pane_provider_limit(missing_run_id, &grok, WEEKLY_LIMIT_PANE)
            .await
            .expect("dialog refusal must still be returned on DbError");
        assert!(dialog.requeue_failed());
        let rendered = dialog.to_string();
        assert!(
            rendered.contains("execution requeue failed"),
            "expected truthful failure message, got: {rendered}"
        );
        assert!(
            !rendered.contains("execution requeued"),
            "must not claim requeue succeeded on DbError: {rendered}"
        );
        assert_ne!(
            state.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Dropped),
            "pending engine probe must not be dropped when requeue fails"
        );

        // StopFailure path: returns false so event fan-out continues.
        let event = grok
            .normalize_progress_event(&serde_json::json!({
                "hookEventName": "stop_failure",
                "sessionId": "grok-sess",
                "error": "rate_limit",
                "errorDetails": "You hit your weekly limit.",
            }))
            .unwrap();
        let incoming = boss_engine_runtime::events_socket::IncomingHookEvent::resolve(
            &grok,
            event,
            Some(missing_run_id.to_owned()),
            None,
            None,
        );
        assert!(
            !state.requeue_on_grok_stop_failure_if_provider_limited(&incoming).await,
            "StopFailure must return false on DbError so event fan-out continues"
        );
        assert_ne!(
            state.probe_lifecycle_state(&probe_id),
            Some(ProbeDeliveryState::Dropped),
            "pending engine probe must remain untouched after failed StopFailure requeue"
        );
    }

    #[test]
    fn provider_limit_dialog_outcome_rendering_and_detail_classifier() {
        let requeued = ProviderLimitDialogOnScreen {
            driver: "grok".to_owned(),
            provider_message: "You hit your weekly limit".to_owned(),
            outcome: ProviderLimitDialogOutcome::Requeued,
        };
        let stopped = ProviderLimitDialogOnScreen {
            driver: "grok".to_owned(),
            provider_message: "You hit your weekly limit".to_owned(),
            outcome: ProviderLimitDialogOutcome::Stopped,
        };
        let failed = ProviderLimitDialogOnScreen {
            driver: "grok".to_owned(),
            provider_message: "You hit your weekly limit".to_owned(),
            outcome: ProviderLimitDialogOutcome::RequeueFailed,
        };

        let requeued_text = requeued.to_string();
        let stopped_text = stopped.to_string();
        let failed_text = failed.to_string();

        assert!(requeued_text.contains("execution requeued"));
        assert!(stopped_text.contains("execution stopped on a provider limit"));
        assert!(!stopped_text.contains("execution requeued"));
        assert!(!stopped_text.contains("execution requeue failed"));
        assert!(failed_text.contains("execution requeue failed"));

        assert!(!ProviderLimitDialogOnScreen::is_requeue_failed_detail(&requeued_text));
        assert!(!ProviderLimitDialogOnScreen::is_requeue_failed_detail(&stopped_text));
        assert!(ProviderLimitDialogOnScreen::is_requeue_failed_detail(&failed_text));
    }
}
