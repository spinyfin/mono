//! Engine-level quota notices and effective driver routing.
//!
//! Presentation only: dispatch already withholds exhausted drivers. This
//! module turns that same availability read model into health issues and
//! traffic-split snapshots, and pushes both when exhaustion is recorded,
//! changes, enters a probe, or clears — including when a reset deadline
//! elapses without anyone reopening Settings.

use super::*;
use boss_protocol::{DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND, DriverEffectiveRouting, DriverTrafficSplit, EngineHealthIssue};
use boss_work_db::DriverAvailability;

const RESET_DEADLINE_ID: &str = "driver_availability_reset";

#[derive(Debug, Default)]
pub(super) struct PublishedAvailability {
    last: StdMutex<Option<AvailabilityFingerprint>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AvailabilityFingerprint {
    availability: DriverAvailability,
    issues: Vec<(String, String)>,
    conditions: Vec<boss_protocol::EngineCondition>,
}

impl AvailabilityFingerprint {
    pub(super) fn of(
        availability: &DriverAvailability,
        conditions: &[boss_protocol::EngineCondition],
        now_epoch_s: i64,
    ) -> Self {
        let issues = quota_health_issues(availability, now_epoch_s)
            .into_iter()
            .map(|issue| (issue.title, issue.body))
            .collect();
        Self {
            availability: availability.clone(),
            issues,
            conditions: conditions
                .iter()
                .cloned()
                .map(|mut condition| {
                    // Driver evidence renders observation ages and reset countdowns.
                    // Timestamps retain observation changes; CI evidence retains
                    // changing PR sets and retry decisions; near-limit evidence
                    // retains the selected window label and usage while stripping
                    // the aging countdown and observation-age fragments.
                    match condition.kind {
                        boss_protocol::ConditionKind::CiInfrastructureFailure => {}
                        boss_protocol::ConditionKind::DriverQuotaNearLimit => {
                            condition.evidence = stabilize_near_limit_evidence(&condition.evidence);
                        }
                        _ => condition.evidence.clear(),
                    }
                    condition
                })
                .collect(),
        }
    }
}

fn stabilize_near_limit_evidence(evidence: &str) -> String {
    let Some((head, rest)) = evidence.split_once("% used, ") else {
        return String::new();
    };
    let Some((reset_part, after_reset)) = rest.split_once("; client-triggered observation ") else {
        return String::new();
    };
    let source_suffix = after_reset.split_once("; source: ").map_or("", |(_, source)| source);
    let reset_kind = if reset_part.starts_with("resets ") {
        "resets"
    } else {
        reset_part
    };
    format!("{head}% used, {reset_kind}; source: {source_suffix}")
}

pub(super) fn traffic_split_event(availability: &DriverAvailability) -> FrontendEvent {
    FrontendEvent::DriverTrafficSplitResult {
        split: availability.configured,
        routing: availability.routing(),
    }
}

pub(super) fn quota_health_issues(availability: &DriverAvailability, now_epoch_s: i64) -> Vec<EngineHealthIssue> {
    availability
        .blocked
        .iter()
        .map(|block| {
            if block.credentials {
                return EngineHealthIssue {
                    kind: "driver_credentials_unavailable".to_owned(),
                    severity: "error".to_owned(),
                    title: format!("{} credentials missing; sign in on the host", driver_display_name(&block.driver)),
                    body: format!("{}\n\nNew dispatch avoids this driver. Sign in to its CLI on this host. Authentication is checked every minute and dispatch resumes automatically after a successful probe. Item retries are unchanged.", block.provider_message),
                };
            }
            let when = if block.probing {
                format!("A re-probe is held {}", boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s))
            } else if block.reset_reported {
                format!("Quota resets {}", boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s))
            } else {
                // The provider gave no reset time; the deadline is only when
                // another attempt is allowed.
                format!(
                    "The provider gave no reset time. Quota will be checked again {}",
                    boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s)
                )
            };
            let routing = if availability.all_unavailable {
                "No allocated driver remains available; new work waits until a quota is available again.".to_owned()
            } else {
                format!(
                    "Allocated work is using {} until then. Work-kind capabilities and explicit pins can still restrict routing further.",
                    format_effective(availability.effective.as_ref())
                )
            };
            EngineHealthIssue {
                kind: DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND.to_owned(),
                severity: if availability.all_unavailable {
                    "error".to_owned()
                } else {
                    "warning".to_owned()
                },
                title: format!("{} quota exhausted", driver_display_name(&block.driver)),
                body: format!("{}\n\n{when}. {routing}", block.provider_message),
            }
        })
        .collect()
}

fn driver_display_name(driver: &str) -> String {
    boss_engine_driver::DriverRegistry::shared()
        .get(driver)
        .map_or_else(|| driver.to_owned(), |d| d.descriptor().label.to_owned())
}

fn format_effective(split: Option<&DriverTrafficSplit>) -> String {
    let Some(split) = split else {
        return "no remaining drivers".to_owned();
    };
    let parts: Vec<_> = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .into_iter()
        .filter_map(|driver| {
            let share = split.share_for(driver)?;
            (share > 0).then(|| format!("{} ({share}%)", driver_display_name(driver)))
        })
        .collect();
    match parts.as_slice() {
        [] => "no remaining drivers".to_owned(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

async fn recover_credential_holds(work_db: &WorkDb, quota: &Arc<boss_engine_driver_quota::QuotaCache>) -> Result<bool> {
    let failures = work_db.driver_credential_failures()?;
    if failures.is_empty() {
        return Ok(false);
    }
    let mut probes = tokio::task::JoinSet::new();
    for (driver, failure) in failures {
        let quota = Arc::clone(quota);
        boss_task_scope::spawn_into(&mut probes, async move {
            let ok = quota.probe_credentials(&driver).await;
            (driver, failure.generation, ok)
        });
    }
    let mut changed = false;
    while let Some(joined) = probes.join_next().await {
        match joined {
            Ok((driver, generation, true)) => {
                changed |= work_db.clear_driver_credential_failure(&driver, &generation)?;
            }
            Ok((_, _, false)) => {}
            Err(error) => tracing::error!(?error, "driver credential recovery probe task failed"),
        }
    }
    Ok(changed)
}

impl ServerState {
    pub(super) fn traffic_split_event(&self) -> FrontendEvent {
        match self.work_db.driver_availability() {
            Ok(availability) => traffic_split_event(&availability),
            Err(error) => {
                tracing::warn!(?error, "driver availability: falling back to the configured split");
                FrontendEvent::DriverTrafficSplitResult {
                    split: self.work_db.get_driver_traffic_split().unwrap_or_default(),
                    routing: DriverEffectiveRouting::default(),
                }
            }
        }
    }

    pub(super) fn quota_health_issues(&self) -> Vec<EngineHealthIssue> {
        match self.work_db.driver_availability() {
            Ok(availability) => quota_health_issues(&availability, boss_engine_utils::epoch_time::now_epoch_secs()),
            Err(error) => {
                tracing::warn!(?error, "driver availability: could not load quota health");
                Vec::new()
            }
        }
    }

    async fn recover_driver_credentials(self: &Arc<Self>) {
        match recover_credential_holds(&self.work_db, &self.driver_quota).await {
            Ok(true) => self.execution_coordinator.kick(),
            Ok(false) => {}
            Err(error) => tracing::error!(?error, "could not recover driver credential holds"),
        }
    }

    pub(super) async fn publish_driver_availability_if_changed(self: &Arc<Self>) {
        let availability = match self.work_db.driver_availability() {
            Ok(availability) => availability,
            Err(error) => {
                tracing::warn!(?error, "driver availability: could not load routing snapshot");
                return;
            }
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let current_conditions = conditions::build_current_conditions(self);
        let fingerprint = AvailabilityFingerprint::of(&availability, &current_conditions, now);
        {
            let mut last = self
                .driver_availability
                .last
                .lock()
                .expect("driver availability lock poisoned");
            if *last == Some(fingerprint.clone()) {
                self.reschedule_reset_deadline(&availability);
                return;
            }
            *last = Some(fingerprint);
        }
        self.reschedule_reset_deadline(&availability);
        self.broadcast_engine_health().await;
        let envelope = FrontendEventEnvelope::push(traffic_split_event(&availability));
        self.topic_broker.publish(TOPIC_DRIVER_TRAFFIC_SPLIT, envelope).await;
    }

    fn reschedule_reset_deadline(&self, availability: &DriverAvailability) {
        let Some(wheel) = self.timer_wheel.get() else {
            return;
        };
        match availability
            .blocked
            .iter()
            .filter(|block| !block.credentials)
            .map(|block| block.until_epoch_s)
            .min()
        {
            Some(until) => {
                let now = boss_engine_utils::epoch_time::now_epoch_secs();
                let delay = Duration::from_secs(u64::try_from(until.saturating_sub(now).max(0)).unwrap_or(0));
                wheel.schedule_after(RESET_DEADLINE_ID, delay);
            }
            None => wheel.cancel(RESET_DEADLINE_ID),
        }
    }

    /// Re-run each auth-failed driver's real credential check and clear its
    /// durable failure only when `check_authentication()` returns
    /// [`boss_engine_driver::DriverAuthCheckOutcome::Authenticated`].
    ///
    /// This is a real credential check, never a timer expiry: if the user has
    /// not signed in (or the check is inconclusive), the failure remains active.
    pub(super) async fn recheck_driver_auth_failures(self: &Arc<Self>) -> bool {
        recheck_driver_auth_failures_with(
            &self.work_db,
            boss_engine_utils::epoch_time::now_epoch_secs,
            |slug| async move {
                let driver = match boss_engine_driver::DriverRegistry::shared().require_for_auth(&slug) {
                    Ok(driver) => driver,
                    Err(err) => {
                        return boss_engine_driver::DriverAuthCheckOutcome::Inconclusive(
                            boss_engine_driver::sanitize_auth_reason(&format!(
                                "could not resolve driver `{slug}` for auth check: {err:#}"
                            )),
                        );
                    }
                };
                driver.check_authentication().await
            },
        )
        .await
    }

    /// Push health and traffic-split snapshots when exhaustion changes, and
    /// when a reset or probe hold elapses so the display updates without a
    /// Settings reopen.
    pub fn spawn_driver_availability_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        boss_event_bus::spawn_supervised("engine_driver_availability", move || {
            let weak_state = weak_state.clone();
            async move {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                let mut events = state.event_bus.subscribe(TopicFilter::kinds([
                    EventKind::ExecutionTerminal,
                    EventKind::ExecutionStatusChanged,
                    EventKind::DispatchReady,
                    EventKind::WorkItemChanged,
                    EventKind::TaskTerminal,
                    EventKind::PrMerged,
                    EventKind::Timer,
                ]));
                state.publish_driver_availability_if_changed().await;
                drop(state);
                // Outside the loop so unrelated timer events cannot keep
                // postponing the fallback refresh.
                let mut fallback = tokio::time::interval(Duration::from_secs(60));
                fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                fallback.tick().await;
                let (recovery_tx, mut recovery_rx) = tokio::sync::mpsc::channel::<()>(1);
                let mut recovery_task: Option<tokio::task::JoinHandle<()>> = None;
                loop {
                    tokio::select! {
                        event = events.recv() => {
                            let Some(event) = event else {
                                tracing::warn!(
                                    "driver-availability broadcaster: event bus closed; quota notices will no longer push"
                                );
                                return;
                            };
                            if let Event::Timer { deadline_id } = &event
                                && deadline_id != RESET_DEADLINE_ID
                            {
                                continue;
                            }
                        }
                        _ = fallback.tick() => {
                            if recovery_task.as_ref().is_none_or(tokio::task::JoinHandle::is_finished)
                                && let Some(state) = weak_state.upgrade()
                            {
                                let tx = recovery_tx.clone();
                                recovery_task = Some(boss_task_scope::spawn(async move {
                                    state.recover_driver_credentials().await;
                                    state.recheck_driver_auth_failures().await;
                                    let _ = tx.try_send(());
                                }));
                            }
                        }
                        Some(()) = recovery_rx.recv() => {
                            recovery_task = None;
                        }
                    }
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    state.publish_driver_availability_if_changed().await;
                }
            }
        })
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use boss_engine_driver_quota::{DriverQuotaProbe, QuotaCache};
    use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Probe(AtomicBool);

    #[async_trait::async_trait]
    impl DriverQuotaProbe for Probe {
        fn driver(&self) -> &'static str {
            "agy"
        }
        async fn probe(&self) -> DriverQuotaOutcome {
            if self.0.load(Ordering::SeqCst) {
                DriverQuotaOutcome::Reading(DriverQuotaReading {
                    windows: Vec::new(),
                    used_percent: 0.0,
                    window: DriverQuotaWindow::Weekly,
                    resets_at_epoch_s: None,
                    resets_at_text: None,
                    display_only_reason: None,
                    source: "fixture".into(),
                })
            } else {
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::NotAuthenticated,
                    reason: "sign in".into(),
                }
            }
        }
    }

    #[tokio::test]
    async fn background_recovery_keeps_failed_probes_held_and_restores_a_successful_driver() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        let probe = Arc::new(Probe(AtomicBool::new(false)));
        let quota = Arc::new(QuotaCache::new(vec![probe.clone()]));
        boss_work_db::test_support::record_driver_credential_failure(
            &db,
            &boss_work_db::DriverCredentialsUnavailable::new("agy", "missing"),
        )
        .unwrap();
        assert!(!recover_credential_holds(&db, &quota).await.unwrap());
        let held = db.driver_availability().unwrap();
        for driver in ["agy", "agy-3p"] {
            assert!(
                held.blocked
                    .iter()
                    .any(|block| block.driver == driver && block.credentials)
            );
        }
        probe.0.store(true, Ordering::SeqCst);
        assert!(recover_credential_holds(&db, &quota).await.unwrap());
        assert!(db.driver_credential_failures().unwrap().is_empty());
        assert!(db.driver_availability().unwrap().blocked.is_empty());
    }

    struct BarrierCredentialProbe {
        driver: &'static str,
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait::async_trait]
    impl boss_engine_driver_quota::DriverCredentialProbe for BarrierCredentialProbe {
        fn driver(&self) -> &'static str {
            self.driver
        }
        async fn probe_credentials(&self) -> bool {
            self.barrier.wait().await;
            true
        }
    }

    #[tokio::test]
    async fn recovery_probes_multiple_held_drivers_concurrently_including_kiro() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        // Both probes must reach the barrier simultaneously; sequential probing would deadlock.
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let quota = Arc::new(QuotaCache::new(Vec::new()).with_credential_probes(vec![
            Arc::new(BarrierCredentialProbe {
                driver: "agy",
                barrier: Arc::clone(&barrier),
            }),
            Arc::new(BarrierCredentialProbe {
                driver: "kiro",
                barrier,
            }),
        ]));
        for driver in ["agy", "kiro"] {
            boss_work_db::test_support::record_driver_credential_failure(
                &db,
                &boss_work_db::DriverCredentialsUnavailable::new(driver, "missing"),
            )
            .unwrap();
        }
        let changed = tokio::time::timeout(Duration::from_secs(5), recover_credential_holds(&db, &quota))
            .await
            .expect("concurrent credential probes must not deadlock")
            .unwrap();
        assert!(changed);
        assert!(db.driver_credential_failures().unwrap().is_empty());
    }
}

async fn recheck_driver_auth_failures_with<F, Fut>(
    work_db: &boss_work_db::WorkDb,
    now_fn: impl Fn() -> i64,
    mut check_driver: F,
) -> bool
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = boss_engine_driver::DriverAuthCheckOutcome>,
{
    let failures = match work_db.list_driver_auth_failures() {
        Ok(failures) if failures.is_empty() => return false,
        Ok(failures) => failures,
        Err(error) => {
            tracing::warn!(?error, "driver availability: could not list active auth failures");
            return false;
        }
    };
    let mut any_cleared = false;
    for slug in failures.into_keys() {
        let outcome = check_driver(slug.clone()).await;
        let now = now_fn();
        match work_db.clear_driver_auth_failure_after_check(&slug, &outcome, now) {
            Ok(true) => {
                tracing::info!(
                    driver = %slug,
                    "driver availability: active credential check succeeded; cleared auth failure"
                );
                any_cleared = true;
            }
            Ok(false) => {
                tracing::debug!(
                    driver = %slug,
                    ?outcome,
                    "driver availability: active credential check did not clear auth failure"
                );
            }
            Err(error) => {
                tracing::warn!(
                    driver = %slug,
                    ?error,
                    "driver availability: could not update auth failure state after credential check"
                );
            }
        }
    }
    any_cleared
}

#[cfg(test)]
mod auth_recheck_tests {
    use super::*;
    use boss_engine_driver::{DriverAuthCheckOutcome, DriverAuthFailure};

    #[tokio::test]
    async fn recheck_clears_driver_auth_failure_only_when_check_returns_authenticated() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        let t0 = 1_796_000_000;
        db.record_driver_auth_failure(&DriverAuthFailure::new("claude", "OAuth token has expired"), t0)
            .unwrap();

        // Inconclusive keeps the auth failure active.
        let cleared = recheck_driver_auth_failures_with(
            &db,
            || t0 + 60,
            |_| async { DriverAuthCheckOutcome::Inconclusive("temporary network error".to_owned()) },
        )
        .await;
        assert!(!cleared);
        assert!(db.list_driver_auth_failures().unwrap().contains_key("claude"));

        // Unauthenticated keeps the auth failure active.
        let cleared =
            recheck_driver_auth_failures_with(
                &db,
                || t0 + 120,
                |slug| async move {
                    DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new(slug, "still signed out"))
                },
            )
            .await;
        assert!(!cleared);
        assert!(db.list_driver_auth_failures().unwrap().contains_key("claude"));

        // Authenticated clears the auth failure and restores availability.
        let cleared =
            recheck_driver_auth_failures_with(&db, || t0 + 180, |_| async { DriverAuthCheckOutcome::Authenticated })
                .await;
        assert!(cleared);
        assert!(db.list_driver_auth_failures().unwrap().is_empty());
    }
}
