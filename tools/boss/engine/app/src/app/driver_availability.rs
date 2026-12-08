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
        match availability.blocked.iter().map(|block| block.until_epoch_s).min() {
            Some(until) => {
                let now = boss_engine_utils::epoch_time::now_epoch_secs();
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
                        _ = fallback.tick() => {}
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
