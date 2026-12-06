use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::Result;
use boss_feature_flags::FeatureFlagsStore;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::{
    dispatcher::BgCoordinatorDispatcher,
    lifecycle::{Host, Session},
};
use crate::coordinator_tmux::CoordinatorRestartFailures;
use crate::gatekeeper_timeout_sweep::GatekeeperTimeoutSweep;
use crate::work::GatekeeperSessionEndOutcome;

const POLL: Duration = Duration::from_secs(10);
// Seven days of coordinator_usage_slices, observed via boss cost rows on
// 2026-12-04: 81 measured hourly slices across six sessions; first-slice
// peaks 92,143..116,568, median overall 230,160, p95 365,353. 150k leaves
// 28% headroom above the largest first slice while bounding accumulated
// history below the interactive median. Background usage may be absent
// before its capture is enabled; the resolved-event/idle limit still applies.
pub const ROTATION_CONTEXT_TOKENS: u64 = 150_000;

pub fn should_rotate(idle: bool, peak_context: u64, resolved: u64, idle_for: Duration) -> bool {
    idle && (peak_context >= ROTATION_CONTEXT_TOKENS || (resolved >= 20 && idle_for >= Duration::from_secs(300)))
}

#[derive(bon::Builder)]
pub struct Supervisor {
    pub host: Host,
    pub feature_flags: Arc<FeatureFlagsStore>,
    pub publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher>,
    pub design_docs: Arc<boss_engine_design_docs::DesignDocsService>,
    #[builder(default = POLL)]
    pub poll_interval: Duration,
    #[builder(default = Duration::from_secs(boss_protocol::GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS))]
    pub sweep_interval: Duration,
    #[builder(default = crate::work::GATEKEEPER_QUEUED_DEADLINE_SECS)]
    pub queued_deadline_secs: i64,
    #[builder(default = crate::work::GATEKEEPER_EVALUATION_DEADLINE_SECS)]
    pub evaluation_deadline_secs: i64,
}

/// Dropping/sending shutdown detaches the service but leaves tmux alive for
/// the next engine. Disabling the feature instead revokes and kills it.
pub fn spawn_bg_coordinator_supervisor(supervisor: Supervisor) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let (shutdown, mut stop) = watch::channel(false);
    let handle = tokio::spawn(async move {
        let available = Arc::new(AtomicBool::new(
            supervisor.feature_flags.is_enabled("background_coordinator"),
        ));
        let probe = available.clone();
        let (cancel_tx, mut cancels) = mpsc::unbounded_channel();
        let sweep = Arc::new(
            GatekeeperTimeoutSweep::builder()
                .work_db(supervisor.host.db.clone())
                .feature_flags(supervisor.feature_flags.clone())
                .queued_deadline_secs(supervisor.queued_deadline_secs)
                .evaluation_deadline_secs(supervisor.evaluation_deadline_secs)
                .publisher(supervisor.publisher.clone())
                .is_available(Arc::new(move || probe.load(Ordering::Acquire)))
                .on_cancel(Arc::new(move |summary| {
                    let _ = cancel_tx.send(summary.event_id.clone());
                }))
                .build(),
        );
        let dispatcher = BgCoordinatorDispatcher::builder()
            .db(supervisor.host.db.clone())
            .observer(supervisor.host.observer.clone())
            .generations(supervisor.host.paths.generations.clone())
            .sweep(sweep.clone())
            .design_docs(supervisor.design_docs.clone())
            .build();
        let mut session = None;
        let mut failures = CoordinatorRestartFailures::new();
        let mut retry_at = Instant::now();
        let mut last_active = Instant::now();
        let mut started = false;
        let mut demand = false;
        let mut was_enabled = false;
        let mut cancelled_at: Option<Instant> = None;
        sweep
            .run_startup_reconciliation(boss_engine_utils::epoch_time::now_epoch_secs())
            .await;
        let poll = supervisor.poll_interval;
        // Timeout promotion runs independently even when an ACP setup stalls.
        let timeout_task =
            crate::gatekeeper_timeout_sweep::spawn_loop_with_interval(sweep.clone(), supervisor.sweep_interval);
        loop {
            let enabled = supervisor.feature_flags.is_enabled("background_coordinator");
            if !enabled {
                available.store(false, Ordering::Release);
                let _ = supervisor.host.db.set_bg_coordinator_available(false);
                if was_enabled || session.is_some() || !started {
                    if let Err(error) = supervisor.host.retire(session.take()).await {
                        supervisor.host.observer.health(Some(format!("{error:#}")));
                        started = false;
                    } else {
                        supervisor.host.observer.health(None);
                        started = true;
                    }
                }
                failures.record_success();
                demand = false;
                sweep.run_pass(boss_engine_utils::epoch_time::now_epoch_secs()).await;
            } else if Instant::now() >= retry_at && failures.consecutive_failures() < CoordinatorRestartFailures::LIMIT
            {
                if !was_enabled {
                    started = false;
                }
                let cancel_stalled = if let (Some(since), Some(live)) = (cancelled_at, &session) {
                    if live.service.is_idle().await.unwrap_or(false) {
                        cancelled_at = None;
                        false
                    } else {
                        since.elapsed() >= poll
                    }
                } else {
                    false
                };
                let result = if cancel_stalled {
                    Err(anyhow::anyhow!("background turn did not finish after cancellation"))
                } else {
                    supervisor
                        .pass(
                            &mut session,
                            &mut started,
                            &mut demand,
                            &mut last_active,
                            &mut cancelled_at,
                            &dispatcher,
                        )
                        .await
                };
                match result {
                    Ok(healthy) => {
                        available.store(true, Ordering::Release);
                        if let Err(error) = supervisor.host.db.set_bg_coordinator_available(true) {
                            tracing::error!(?error, "background ingress availability update failed");
                        }
                        supervisor.host.observer.health(None);
                        if healthy {
                            failures.record_success();
                        }
                    }
                    Err(error) => {
                        if let Some(live) = session.as_ref() {
                            match supervisor.host.db.requeue_evaluating_gatekeeper_events_for_session(
                                &live.record.spawn_token,
                                "background coordinator session ended",
                            ) {
                                Ok(outcomes) => {
                                    let promoted: Vec<_> = outcomes
                                        .into_iter()
                                        .filter_map(|outcome| match outcome {
                                            GatekeeperSessionEndOutcome::Passthrough(summary) => Some(*summary),
                                            GatekeeperSessionEndOutcome::Requeued { .. } => None,
                                        })
                                        .collect();
                                    sweep.notify_promoted(&promoted).await;
                                }
                                Err(requeue_error) => {
                                    tracing::error!(
                                        ?requeue_error,
                                        "failed to requeue evaluating gatekeeper events after session end"
                                    );
                                }
                            }
                        }
                        failures.record_failure();
                        retry_at =
                            Instant::now() + CoordinatorRestartFailures::churn_backoff(failures.consecutive_failures());
                        supervisor.host.observer.health(Some(format!("{error:#}")));
                        if let Err(retire) = supervisor.host.retire(session.take()).await {
                            tracing::error!(?retire, "background coordinator teardown failed");
                        }
                        started = false;
                        cancelled_at = None;
                        if failures.consecutive_failures() >= CoordinatorRestartFailures::LIMIT {
                            available.store(false, Ordering::Release);
                            let _ = supervisor.host.db.set_bg_coordinator_available(false);
                            sweep.run_pass(boss_engine_utils::epoch_time::now_epoch_secs()).await;
                        }
                    }
                }
            }
            was_enabled = enabled;
            tokio::select! {
                _ = stop.changed() => break,
                Some(event) = cancels.recv() => {
                    if let Some(session) = &session {
                        match dispatcher.cancel(session, &event).await {
                            Ok(true) => { cancelled_at.get_or_insert(Instant::now()); }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(?error, "background timeout cancellation failed");
                                cancelled_at = Some(Instant::now() - poll);
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(if retry_at > Instant::now() { poll.min(retry_at.saturating_duration_since(Instant::now())) } else { poll }) => {}
            }
        }
        timeout_task.abort();
        let _ = timeout_task.await;
        if let Some(session) = session {
            session.service.shutdown().await;
        }
    });
    (shutdown, handle)
}

impl Supervisor {
    async fn pass(
        &self,
        session: &mut Option<Session>,
        started: &mut bool,
        demand: &mut bool,
        last_active: &mut Instant,
        cancelled_at: &mut Option<Instant>,
        dispatcher: &BgCoordinatorDispatcher,
    ) -> Result<bool> {
        if !*started {
            // Only adopt after full setup was durably acknowledged. Fresh
            // engines preflight without creating an agent or tmux session.
            *session = self.host.adopt().await?;
            if session.is_none() {
                self.host.preflight().await?;
            }
            *started = true;
        }
        let events = self.host.db.active_bg_coordinator_events()?;
        *demand |= !events.is_empty();
        let healthy = session.is_some();
        if session.is_none() && *demand {
            *session = Some(self.host.launch().await?);
            *last_active = Instant::now();
        }
        if let Some(live) = session.as_ref() {
            self.host.check(live).await?;
            if dispatcher.drain(live).await? {
                cancelled_at.get_or_insert(Instant::now());
            }
            let idle = live.service.is_idle().await? && self.host.db.active_bg_coordinator_events()?.is_empty();
            if !idle {
                *last_active = Instant::now();
            }
            let peak_context = self
                .host
                .db
                .bg_coordinator_peak_context(&live.record.spawn_token)?
                .max(live.service.peak_context_tokens().await?);
            if should_rotate(
                idle,
                peak_context,
                self.host.db.bg_coordinator_finished_count(&live.record.spawn_token)?,
                last_active.elapsed(),
            ) {
                self.host.retire(session.take()).await?;
                // Stay lazy after rotation; the next event starts a generation.
                *demand = false;
            }
        }
        Ok(healthy)
    }
}
