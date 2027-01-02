//! Engine-level quota notices and effective driver routing.
//!
//! Presentation only: dispatch already withholds exhausted drivers. This
//! module turns that same availability read model into health issues and
//! traffic-split snapshots, and pushes both when exhaustion is recorded,
//! changes, enters a probe, or clears — including when a reset deadline
//! elapses without anyone reopening Settings.

use super::*;
use boss_engine_callback_loops as callbacks;
use boss_protocol::{
    DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND, DriverEffectiveRouting, DriverTrafficLevelsStatus, DriverTrafficSplit,
    EngineHealthIssue,
};
use boss_work_db::DriverAvailability;

const RESET_DEADLINE_ID: &str = "driver_availability_reset";

#[derive(Debug, Default)]
pub(super) struct PublishedAvailability {
    last: StdMutex<Option<AvailabilityFingerprint>>,
    /// Whether the last quota snapshot pushed to subscribers still listed
    /// drivers in flight, so a final one is owed.
    quota_pending_sent: tokio::sync::Mutex<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AvailabilityFingerprint {
    availability: DriverAvailability,
    issues: Vec<(String, String)>,
    conditions: Vec<boss_protocol::EngineCondition>,
    dispatch: Vec<boss_protocol::DriverDispatchStatus>,
}

impl AvailabilityFingerprint {
    pub(super) fn of(
        availability: &DriverAvailability,
        conditions: &[boss_protocol::EngineCondition],
        dispatch: Vec<boss_protocol::DriverDispatchStatus>,
        now_epoch_s: i64,
    ) -> Self {
        let issues = quota_health_issues(availability, now_epoch_s)
            .into_iter()
            .map(|issue| (issue.title, issue.body))
            .collect();
        Self {
            availability: availability.clone(),
            issues,
            dispatch,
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
                        boss_protocol::ConditionKind::CiInfrastructureFailure
                        | boss_protocol::ConditionKind::CiStalled
                        | boss_protocol::ConditionKind::DriverCreditState
                        | boss_protocol::ConditionKind::BedrockBudgetNearLimit
                        | boss_protocol::ConditionKind::BedrockBudgetHeld
                        | boss_protocol::ConditionKind::OpenRouterBudgetNearLimit
                        | boss_protocol::ConditionKind::OpenRouterBudgetHeld => {}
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

pub fn traffic_split_event(availability: &DriverAvailability, levels: DriverTrafficLevelsStatus) -> FrontendEvent {
    FrontendEvent::DriverTrafficSplitResult {
        split: availability.configured,
        routing: availability.routing(),
        levels,
    }
}

pub fn quota_health_issues(availability: &DriverAvailability, now_epoch_s: i64) -> Vec<EngineHealthIssue> {
    availability
        .blocked
        .iter()
        .map(|block| {
            if block.driver == boss_protocol::DRIVER_SLUG_OPENROUTER {
                return EngineHealthIssue {
                    kind: if block.credentials { "driver_credentials_unavailable" } else { DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND }.to_owned(),
                    severity: "warning".to_owned(),
                    title: if block.credentials { "OpenRouter API key missing" } else { "OpenRouter temporarily unavailable" }.to_owned(),
                    body: if block.credentials {
                        "Add the OpenRouter API key in Settings. The key file is checked every minute and pinned work resumes automatically. Task retry counts are unchanged.".to_owned()
                    } else {
                        format!("{}\n\nPinned OpenRouter work can retry {}. Other drivers are unaffected; task retry counts are unchanged.", block.provider_message, boss_engine_utils::epoch_time::due_phrase(block.until_epoch_s, now_epoch_s))
                    },
                };
            }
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
    fn driver_traffic_levels_status(&self) -> DriverTrafficLevelsStatus {
        self.work_db.driver_traffic_levels_status().unwrap_or_default()
    }

    fn traffic_split_fallback(&self, levels: DriverTrafficLevelsStatus) -> FrontendEvent {
        FrontendEvent::DriverTrafficSplitResult {
            split: self.work_db.get_driver_traffic_split().unwrap_or_default(),
            routing: DriverEffectiveRouting::default(),
            levels,
        }
    }

    pub(super) fn traffic_split_event(&self) -> FrontendEvent {
        let levels = self.driver_traffic_levels_status();
        match self.work_db.driver_availability() {
            Ok(availability) => traffic_split_event(&availability, levels),
            Err(error) => {
                tracing::warn!(?error, "driver availability: falling back to the configured split");
                self.traffic_split_fallback(levels)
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
        let _ = self.publish_and_traffic_split_event().await;
    }

    fn has_active_route_trial_for_driver(&self, driver: &str) -> bool {
        let flag = |name: &str| self.feature_flags.is_enabled(name);
        boss_feature_flags::ROUTE_TRIAL_REGISTRY.iter().any(|spec| {
            let candidate = match spec.candidate {
                boss_feature_flags::TrialCandidate::Driver(slug)
                | boss_feature_flags::TrialCandidate::Model { driver: slug, .. } => slug,
            };
            candidate == driver
                && boss_feature_flags::trial_state(boss_feature_flags::ROUTE_TRIAL_REGISTRY.as_slice(), spec.key, &flag)
                    == boss_feature_flags::ExperimentState::Split
        })
    }

    /// Withdraw `WorkerKind::Standard` pre-start spawn-failure streaks for
    /// drivers currently persisted at 0% traffic share when no independently
    /// enabled standard dispatch path remains. Re-reads the persisted traffic
    /// split so a concurrent re-enable cannot be clobbered by a stale caller
    /// snapshot, and retries when another pre-start failure updates the streak
    /// between snapshot and removal. Returns `true` if at least one active
    /// threshold-reaching alert was withdrawn.
    pub(super) fn withdraw_disabled_traffic_pre_start_streaks(&self) -> bool {
        const MAX_WITHDRAW_ATTEMPTS: usize = 8;
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::ZERO_SHARE_SPAWN_FAILURE_STREAK_RESET_FLAG)
        {
            return false;
        }
        let tracker = self.execution_coordinator.pre_start_streaks();
        let mut active_withdrawn = false;
        for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            for attempt in 0..MAX_WITHDRAW_ATTEMPTS {
                let current_split = match self.work_db.get_driver_traffic_split() {
                    Ok(split) => split,
                    Err(error) => {
                        tracing::warn!(
                            driver,
                            ?error,
                            "driver_traffic_split: could not re-read persisted split; retaining pre-start streak"
                        );
                        break;
                    }
                };
                if current_split.share_for(driver) != Some(0) {
                    break;
                }
                let Some(latest_execution_id) = tracker.standard_latest_execution_id(driver) else {
                    break;
                };
                if self.has_active_route_trial_for_driver(driver) {
                    break;
                }
                match self.work_db.standard_path_independently_enabled_at_zero_share(
                    driver,
                    current_split,
                    &latest_execution_id,
                ) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            driver,
                            ?error,
                            "driver_traffic_split: could not inspect independent standard paths; retaining pre-start streak"
                        );
                        break;
                    }
                }
                match tracker.try_withdraw_standard_if_latest(driver, &latest_execution_id) {
                    boss_engine_runtime::pre_start_streak::WithdrawStandardOutcome::Absent => break,
                    boss_engine_runtime::pre_start_streak::WithdrawStandardOutcome::Removed(alert) => {
                        if alert.is_some() {
                            tracing::info!(
                                driver,
                                latest_execution_id,
                                attempt,
                                "driver_traffic_split: withdrew standard pre-start spawn-failure streak after traffic set to off"
                            );
                            active_withdrawn = true;
                        }
                        break;
                    }
                    boss_engine_runtime::pre_start_streak::WithdrawStandardOutcome::Stale => {
                        tracing::debug!(
                            driver,
                            latest_execution_id,
                            attempt,
                            "driver_traffic_split: pre-start streak updated during withdrawal; retrying"
                        );
                    }
                }
            }
        }
        active_withdrawn
    }

    pub(super) async fn reconcile_zero_share_pre_start_streaks(self: &Arc<Self>) {
        if self.withdraw_disabled_traffic_pre_start_streaks() {
            let _ = self.publish_and_traffic_split_event_with_health(true).await;
        }
    }

    /// Evaluate availability once, publish to subscribers only when the
    /// fingerprint changed, and return the traffic-split event built from that
    /// same snapshot so callers reply and broadcast cannot drift across a
    /// clock tick.
    pub(super) async fn publish_and_traffic_split_event(self: &Arc<Self>) -> FrontendEvent {
        self.publish_and_traffic_split_event_with_health(false).await
    }

    pub(super) async fn publish_and_traffic_split_event_with_health(
        self: &Arc<Self>,
        force_health_broadcast: bool,
    ) -> FrontendEvent {
        let levels = self.driver_traffic_levels_status();
        let availability = match self.work_db.driver_availability() {
            Ok(availability) => availability,
            Err(error) => {
                tracing::warn!(?error, "driver availability: could not load routing snapshot");
                if force_health_broadcast {
                    self.broadcast_engine_health().await;
                }
                return self.traffic_split_fallback(levels);
            }
        };
        let event = traffic_split_event(&availability, levels);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let current_conditions = conditions::build_current_conditions_with_availability(self, Some(&availability));
        let dispatch = match self.work_db.driver_dispatch_statuses_with_availability(&availability) {
            Ok(dispatch) => dispatch,
            Err(error) => {
                tracing::warn!(?error, "driver availability: could not load dispatch projection");
                Vec::new()
            }
        };
        let fingerprint = AvailabilityFingerprint::of(&availability, &current_conditions, dispatch.clone(), now);
        let changed = {
            let mut last = self
                .driver_availability
                .last
                .lock()
                .expect("driver availability lock poisoned");
            if *last == Some(fingerprint.clone()) {
                None
            } else {
                let has_credits = |value: &AvailabilityFingerprint| {
                    value
                        .conditions
                        .iter()
                        .any(|condition| condition.kind == boss_protocol::ConditionKind::DriverCreditState)
                };
                let credit_presentation_changed = has_credits(&fingerprint) || last.as_ref().is_some_and(has_credits);
                let dispatch_changed = last
                    .as_ref()
                    .is_none_or(|previous| previous.dispatch != fingerprint.dispatch);
                *last = Some(fingerprint);
                Some(credit_presentation_changed || dispatch_changed)
            }
        };
        self.reschedule_reset_deadline(&availability);
        let Some(credit_presentation_changed) = changed else {
            if force_health_broadcast {
                self.broadcast_engine_health_with_availability(&availability).await;
            }
            self.publish_quota_snapshot(false, dispatch).await;
            return event;
        };
        self.broadcast_engine_health_with_availability(&availability).await;
        let envelope = FrontendEventEnvelope::push(event.clone());
        self.topic_broker.publish(TOPIC_DRIVER_TRAFFIC_SPLIT, envelope).await;
        // Routing subscribers must also see credit rollback, expiry and real
        // refusals in the quota row without waiting for Preferences to reopen.
        self.publish_quota_snapshot(credit_presentation_changed, dispatch).await;
        event
    }

    /// Push the quota snapshot when `changed` asks for it, or to close out an
    /// earlier push that listed drivers as still in flight: the app shows
    /// "Checking" until it receives an empty pending list. The lock spans the
    /// read and the publish so a partial cannot arrive after the final one.
    async fn publish_quota_snapshot(&self, changed: bool, dispatch: Vec<boss_protocol::DriverDispatchStatus>) {
        let mut pending_sent = self.driver_availability.quota_pending_sent.lock().await;
        let snapshot = self.driver_quota.cached_snapshot();
        let final_owed = *pending_sent && snapshot.pending_drivers.is_empty();
        if !changed && !final_owed {
            return;
        }
        *pending_sent = !snapshot.pending_drivers.is_empty();
        let snapshot = engine_meta::with_driver_pacing_and_dispatch(&self.work_db, snapshot, dispatch);
        self.topic_broker
            .publish(
                TOPIC_DRIVER_TRAFFIC_SPLIT,
                FrontendEventEnvelope::push(FrontendEvent::DriverQuotaUsageResult { snapshot }),
            )
            .await;
    }

    fn reschedule_reset_deadline(&self, availability: &DriverAvailability) {
        let Some(wheel) = self.timer_wheel.get() else {
            return;
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let blocked_until = availability
            .blocked
            .iter()
            .filter(|block| !block.credentials)
            .map(|block| block.until_epoch_s);
        let pacing_until = availability
            .pacing
            .iter()
            .filter(|p| p.cap == Some(0))
            .filter_map(|p| p.resume_at_epoch_s.or(p.resets_at_epoch_s))
            .filter(|until| *until > now);
        let budget_until = availability
            .bedrock_budget
            .iter()
            .filter(|b| b.held && b.state == boss_protocol::BedrockBudgetState::LimitReached && b.limit_usd != Some(0))
            .map(|b| b.resets_at_epoch_s)
            .filter(|until| *until > now);
        let openrouter_budget_until = availability
            .openrouter_budget
            .iter()
            .filter(|b| {
                b.held && b.state == boss_protocol::OpenRouterBudgetState::LimitReached && b.limit_usd != Some(0)
            })
            .map(|b| b.resets_at_epoch_s)
            .filter(|until| *until > now);
        match blocked_until
            .chain(pacing_until)
            .chain(budget_until)
            .chain(openrouter_budget_until)
            .min()
        {
            Some(until) => {
                let delay = Duration::from_secs(u64::try_from(until.saturating_sub(now).max(0)).unwrap_or(0));
                wheel.schedule_after(RESET_DEADLINE_ID, delay);
            }
            None => wheel.cancel(RESET_DEADLINE_ID),
        }
    }

    /// Push health and traffic-split snapshots when exhaustion changes, and
    /// when a reset or probe hold elapses so the display updates without a
    /// Settings reopen.
    pub fn spawn_driver_availability_broadcaster(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        let handler_state = weak_state.clone();
        callbacks::spawn_custom(
            callbacks::Supervised("engine_driver_availability"),
            callbacks::RegistrationSpec::new(
                "engine_driver_availability",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            false,
            move |recover_credentials| {
                let weak_state = handler_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    if recover_credentials {
                        state.recover_driver_credentials().await;
                    } else {
                        state.reconcile_zero_share_pre_start_streaks().await;
                        state.publish_driver_availability_if_changed().await;
                    }
                }
            },
            move |callback| {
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
                        EventKind::DispatchPathChanged,
                        EventKind::TaskTerminal,
                        EventKind::PrMerged,
                        EventKind::Timer,
                    ]));
                    callback.invoke(false).await;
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
                                    let callback = callback.clone();
                                    recovery_task = Some(boss_task_scope::spawn(async move {
                                        callback.invoke(true).await;
                                        drop(state);
                                        let _ = tx.try_send(());
                                    }));
                                }
                            }
                            Some(()) = recovery_rx.recv() => {
                                recovery_task = None;
                            }
                        }
                        let Some(_state) = weak_state.upgrade() else {
                            return;
                        };
                        callback.invoke(false).await;
                    }
                }
            },
        )
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use boss_engine_driver_quota::{DriverQuotaProbe, QuotaCache};
    use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn openrouter_health_messages_and_capture_fixtures() {
        use boss_engine_driver::AgentDriver;
        let (_dir, db) = boss_work_db::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut availability = db.driver_availability().unwrap();
        let capture = |state: &str, availability: &DriverAvailability| {
            let issues = quota_health_issues(availability, now);
            if let Ok(directory) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
                let payload = serde_json::json!({"report": {"issues": issues},
                    "traffic": {"split": availability.configured, "routing": availability.routing()}});
                std::fs::write(
                    std::path::Path::new(&directory).join(format!("openrouter-{state}.json")),
                    serde_json::to_vec_pretty(&payload).unwrap(),
                )
                .unwrap();
            }
            issues
        };
        assert!(capture("empty", &availability).is_empty());
        boss_work_db::test_support::record_driver_credential_failure(
            &db,
            &boss_work_db::DriverCredentialsUnavailable::new("openrouter", "API key missing"),
        )
        .unwrap();
        availability = db.driver_availability().unwrap();
        let issues = capture("missing-key", &availability);
        assert_eq!(issues[0].title, "OpenRouter API key missing");
        assert!(issues[0].body.contains("Settings"));
        assert!(!issues[0].body.contains("Sign in to its CLI"));
        let driver =
            boss_engine_driver::OpencodeBedrockDriver::for_profile(&boss_engine_driver::opencode::OPENROUTER_PROFILE);
        for class in [
            "authentication",
            "credits_exhausted",
            "rate_limited",
            "no_compliant_provider",
        ] {
            let signal = driver
                .extract_provider_limit(&format!("boss_openrouter_error={class}"), now)
                .unwrap();
            availability.blocked = vec![
                boss_work_db::ActiveDriverBlock::builder()
                    .driver("openrouter")
                    .provider_message(signal.provider_message.clone())
                    .until_epoch_s(now + 1800)
                    .probing(false)
                    .credentials(false)
                    .reset_reported(false)
                    .build(),
            ];
            let issues = capture(class, &availability);
            assert_eq!(issues[0].title, "OpenRouter temporarily unavailable");
            assert!(issues[0].body.contains(&signal.provider_message));
            assert!(issues[0].body.contains("Other drivers are unaffected"));
            assert!(!issues[0].body.contains("Quota resets"));
        }
        availability.blocked.push(
            boss_work_db::ActiveDriverBlock::builder()
                .driver("bedrock")
                .provider_message("Bedrock test hold")
                .until_epoch_s(now + 1800)
                .probing(false)
                .credentials(false)
                .reset_reported(false)
                .build(),
        );
        let issues = capture("multiple", &availability);
        assert!(
            issues
                .iter()
                .any(|issue| issue.title == "OpenRouter temporarily unavailable")
        );
        assert!(issues.iter().any(|issue| issue.title.contains("Bedrock")));
    }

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
                    credits: None,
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
