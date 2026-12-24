//! Detect visible provider usage-limit dialogs on a live worker pane and
//! requeue the execution through the shared provider-limit path.

use super::probes::ProbeOrigin;
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLimitDialogOnScreen {
    pub driver: String,
    pub provider_message: String,
}

impl ProviderLimitDialogOnScreen {
    pub const PREFIX: &'static str = "ProviderLimitDialogOnScreen:";

    pub fn is_provider_limit_detail(detail: &str) -> bool {
        detail.contains(Self::PREFIX)
    }
}

impl std::fmt::Display for ProviderLimitDialogOnScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} pane input refused because {} is stopped on a provider usage-limit dialog ({}); execution requeued",
            Self::PREFIX,
            self.driver,
            self.provider_message,
        )
    }
}

impl std::error::Error for ProviderLimitDialogOnScreen {}

impl ServerState {
    fn driver_slug_for_pane_limit(&self, run_id: &str, driver: &dyn boss_engine_driver::AgentDriver) -> String {
        self.work_db
            .launched_driver_slug(run_id)
            .ok()
            .flatten()
            .filter(|slug| !slug.trim().is_empty())
            .unwrap_or_else(|| driver.descriptor().name.to_owned())
    }

    /// Settle pending and in-flight engine-originated probes (`AutoNudge`,
    /// `HungWait`, `Declaration`, `WaitResume`) as `Dropped` before tearing
    /// down a provider-limited run so `release_worker_pane` does not file
    /// spurious undelivered-probe attention items for engine nudges.
    fn drop_engine_probes_for_provider_limit(&self, run_id: &str, detail: &str) {
        self.drain_pending_probes_matching(run_id, ProbeDeliveryState::Dropped, detail, |probe| {
            probe.origin != ProbeOrigin::Requested
        });
        if let Some(in_flight_id) = self.in_flight_probe_id(run_id)
            && self
                .probe_record(&in_flight_id)
                .is_some_and(|record| record.origin != ProbeOrigin::Requested)
        {
            self.take_in_flight_probe_if(run_id, &in_flight_id, |_| true);
            self.set_probe_lifecycle_detail(&in_flight_id, ProbeDeliveryState::Dropped, Some(detail.to_owned()));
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
    /// `driver`, settle engine probes cleanly and requeue `run_id` through
    /// [`boss_engine_completion::WorkerCompletionHandler::try_requeue_live_provider_limited`].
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
        let driver_slug = self.driver_slug_for_pane_limit(run_id, driver);
        if self
            .work_db
            .provider_limit_suppressed(&driver_slug, &signal)
            .unwrap_or(false)
        {
            return None;
        }
        let dialog = ProviderLimitDialogOnScreen {
            driver: driver_slug.clone(),
            provider_message: signal.provider_message.clone(),
        };
        let detail = dialog.to_string();
        self.drop_engine_probes_for_provider_limit(run_id, &detail);
        let outcome = self
            .completion_handler
            .try_requeue_live_provider_limited(run_id, &driver_slug, signal, now)
            .await?;
        tracing::warn!(
            run_id,
            driver = %driver_slug,
            provider_message = %dialog.provider_message,
            ?outcome,
            "worker pane shows provider usage-limit dialog; classified run as stopped by a provider limit and requeued",
        );
        Some(dialog)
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
        let driver_slug = self.driver_slug_for_pane_limit(run_id, driver.as_ref());
        if self
            .work_db
            .provider_limit_suppressed(&driver_slug, &signal)
            .unwrap_or(false)
        {
            return false;
        }
        let detail = format!(
            "{} StopFailure reported provider usage limit ({}); execution requeued",
            driver_slug, signal.provider_message
        );
        self.drop_engine_probes_for_provider_limit(run_id, &detail);
        let outcome = self
            .completion_handler
            .try_requeue_live_provider_limited(run_id, &driver_slug, signal, now)
            .await;
        tracing::warn!(
            run_id,
            driver = %driver_slug,
            ?outcome,
            "Grok StopFailure reported provider quota exhaustion; requeued execution",
        );
        outcome.is_some()
    }
}
