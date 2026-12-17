//! Event-driven merge-flow reconciler subscriber.
//!
//! Subscribes to the in-process event bus for merge-intent outcomes that the
//! engine observes directly:
//! - [`Event::MergeIntentLeftQueue`] (merge queue departure with reason),
//! - [`Event::DirectMergeAttemptFailed`] (direct-merge failure with classification),
//! - [`Event::PrMergeabilityConflicting`] (PR mergeability changed to conflicting
//!   while a merge intent is active),
//! - [`Event::MergeIntentReadyToSettle`] (conflict resolution landed or PR
//!   mergeability/CI became clean+green while a merge intent is active).
//!
//! When an event arrives, this subscriber acquires the same per-PR apply lock
//! (`with_pr_apply_locks`) as the merge-poller sweep, re-reads authoritative DB
//! state, and drives the exact reconcilers the sweep runs: conflict resolution
//! (`resume_waiting_merge` + `on_conflict_detected`), merge retry once
//! resolution lands and checks are green (`maybe_clear_blocked` +
//! `resume_waiting_merge` + `resume_merge_after_conflict`), and merge-intent
//! state settlement (`settle_after_clean_probe_with_options` + disarm drain).
//!
//! The periodic merge-poller sweep remains untouched as the correctness
//! backstop for dropped events and external GitHub state transitions.
//!
//! Runtime kill switch: `merge_flow_event_bus` (default ON). When turned off,
//! this subscriber becomes a no-op and the sweep-only path runs unchanged.

use std::collections::HashMap;
use std::sync::Arc;

use boss_event_bus::{Event, EventBus, EventKind, TopicFilter, spawn_supervised};
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_feature_flags::{FeatureFlagsStore, MERGE_FLOW_EVENT_BUS_FLAG};
use boss_gh_telemetry::{callers, scope as gh_scope};
use boss_observation_contracts::CompletionRequests;
use boss_work_db::{PendingMergeCheck, TaskStatus, WorkDb, WorkItem};

use crate::host::SweepHost;
use crate::pass::allocate_source_observation_sequences;
use crate::probe::MergeProbe;
use crate::sweep::{SweepHandlers, accept_observation, sweep_one, with_pr_apply_locks};
use crate::{RECONCILE_ONE_TIMEOUT, SweepOutcome};

/// Dependencies injected into [`spawn_merge_flow_subscriber`].
#[derive(bon::Builder)]
pub struct MergeFlowSubscriberServices {
    pub work_db: Arc<WorkDb>,
    pub probe: Arc<dyn MergeProbe>,
    pub publisher: Arc<dyn ExecutionPublisher>,
    pub cube_client: Option<Arc<dyn CubeClient>>,
    pub completion_handler: Option<Arc<dyn CompletionRequests>>,
    pub host: Arc<dyn SweepHost>,
    pub event_bus: Arc<EventBus>,
    /// Live runtime kill switch store (`merge_flow_event_bus`). When `None`,
    /// the subscriber uses the flag's default-enabled behaviour.
    pub feature_flags: Option<Arc<FeatureFlagsStore>>,
}

impl MergeFlowSubscriberServices {
    fn enabled(&self) -> bool {
        self.feature_flags
            .as_deref()
            .is_none_or(|flags| flags.is_enabled(MERGE_FLOW_EVENT_BUS_FLAG))
    }
}

/// Topic filter covering every merge-flow event this subscriber reacts to.
pub fn merge_flow_topic_filter() -> TopicFilter {
    TopicFilter::kinds([
        EventKind::MergeIntentLeftQueue,
        EventKind::DirectMergeAttemptFailed,
        EventKind::PrMergeabilityConflicting,
        EventKind::MergeIntentReadyToSettle,
    ])
}

/// Spawn the supervised merge-flow event subscriber.
///
/// Follows the [`spawn_supervised`] crash-recovery contract: each attempt
/// subscribes to the bus before reconciling active merge intents so no event
/// published during startup or post-panic recovery is missed.
pub fn spawn_merge_flow_subscriber(services: MergeFlowSubscriberServices) -> tokio::task::JoinHandle<()> {
    let services = Arc::new(services);
    spawn_supervised("merge_flow_event", move || {
        let services = Arc::clone(&services);
        async move {
            let mut subscription = services.event_bus.subscribe(merge_flow_topic_filter());
            if services.enabled() {
                reconcile_active_merge_intents(&services).await;
            }
            while let Some(event) = subscription.recv().await {
                if !services.enabled() {
                    continue;
                }
                handle_merge_flow_event(&services, event).await;
            }
        }
    })
}

#[derive(Debug, Clone, Copy)]
enum MergeFlowTrigger<'a> {
    LeftQueue { reason: &'a str },
    DirectMergeFailed { classification: &'a str },
    MergeabilityConflicting,
    ReadyToSettle,
    RecoveryScan,
}

impl MergeFlowTrigger<'_> {
    fn label(self) -> &'static str {
        match self {
            Self::LeftQueue { .. } => "merge_intent_left_queue",
            Self::DirectMergeFailed { .. } => "direct_merge_attempt_failed",
            Self::MergeabilityConflicting => "pr_mergeability_conflicting",
            Self::ReadyToSettle => "merge_intent_ready_to_settle",
            Self::RecoveryScan => "merge_flow_recovery_scan",
        }
    }
}

/// Startup and post-panic crash-recovery pass: inspect active merge intents
/// and drive any item that already has actionable merge-flow state.
async fn reconcile_active_merge_intents(services: &MergeFlowSubscriberServices) {
    let candidates = match services.work_db.list_active_merge_intent_candidates() {
        Ok(candidates) => candidates,
        Err(err) => {
            tracing::warn!(?err, "merge flow subscriber: failed to list active merge intents");
            return;
        }
    };
    for candidate in candidates {
        if !services.enabled() {
            return;
        }
        reconcile_item_for_trigger(
            services,
            &candidate.work_item_id,
            &candidate.pr_url,
            MergeFlowTrigger::RecoveryScan,
        )
        .await;
    }
}

/// Process a single event received from [`merge_flow_topic_filter`].
pub async fn handle_merge_flow_event(services: &MergeFlowSubscriberServices, event: Event) {
    if !services.enabled() {
        return;
    }
    match &event {
        Event::MergeIntentLeftQueue {
            work_item_id,
            pr_url,
            reason,
            ..
        } => {
            reconcile_item_for_trigger(
                services,
                work_item_id,
                pr_url,
                MergeFlowTrigger::LeftQueue {
                    reason: reason.as_str(),
                },
            )
            .await;
        }
        Event::DirectMergeAttemptFailed {
            work_item_id,
            pr_url,
            classification,
            ..
        } => {
            reconcile_item_for_trigger(
                services,
                work_item_id,
                pr_url,
                MergeFlowTrigger::DirectMergeFailed {
                    classification: classification.as_str(),
                },
            )
            .await;
        }
        Event::PrMergeabilityConflicting {
            work_item_id, pr_url, ..
        } => {
            reconcile_item_for_trigger(
                services,
                work_item_id,
                pr_url,
                MergeFlowTrigger::MergeabilityConflicting,
            )
            .await;
        }
        Event::MergeIntentReadyToSettle {
            work_item_id, pr_url, ..
        } => {
            reconcile_item_for_trigger(services, work_item_id, pr_url, MergeFlowTrigger::ReadyToSettle).await;
        }
        _ => {}
    }
}

async fn reconcile_item_for_trigger(
    services: &MergeFlowSubscriberServices,
    work_item_id: &str,
    pr_url: &str,
    trigger: MergeFlowTrigger<'_>,
) {
    if pr_url.is_empty() {
        return;
    }
    let urls = [pr_url.to_owned()];
    with_pr_apply_locks(
        services.work_db.as_ref(),
        &urls,
        Box::pin(reconcile_item_unlocked(services, work_item_id, pr_url, trigger)),
    )
    .await;
}

struct LoadedMergeCandidate {
    candidate: PendingMergeCheck,
    pr_mergeable_state: Option<String>,
    ci_required_state: Option<String>,
}

fn load_candidate(work_db: &WorkDb, work_item_id: &str, pr_url: &str) -> Option<LoadedMergeCandidate> {
    let item = match work_db.get_work_item(work_item_id) {
        Ok(item) => item,
        Err(err) => {
            tracing::debug!(
                work_item_id,
                ?err,
                "merge flow subscriber: could not load work item; skipping",
            );
            return None;
        }
    };
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        return None;
    };
    if task.deleted_at.is_some()
        || task.archived_at.is_some()
        || !matches!(task.status, TaskStatus::InReview | TaskStatus::Blocked)
    {
        return None;
    }
    if task.pr_url.as_deref() != Some(pr_url) {
        return None;
    }
    if work_db.is_parked_or_assume_not(work_item_id, "merge flow event") {
        return None;
    }
    Some(LoadedMergeCandidate {
        candidate: PendingMergeCheck {
            work_item_id: task.id,
            product_id: task.product_id,
            pr_url: pr_url.to_owned(),
        },
        pr_mergeable_state: task.pr_mergeable_state,
        ci_required_state: task.ci_required_state,
    })
}

async fn reconcile_item_unlocked(
    services: &MergeFlowSubscriberServices,
    work_item_id: &str,
    pr_url: &str,
    trigger: MergeFlowTrigger<'_>,
) {
    let work_db = services.work_db.as_ref();
    let publisher = services.publisher.as_ref();
    let host = services.host.as_ref();

    crate::disarm_drain::trace_ended_merge_requests(work_db);
    host.emit_merge_intent_audit(work_db);
    if work_db.merge_disarm_pending(work_item_id, pr_url).unwrap_or(false) {
        crate::disarm_drain::drain_pending_merge_disarms(work_db, services.probe.as_ref(), publisher, host).await;
    }

    let Some(loaded) = load_candidate(work_db, work_item_id, pr_url) else {
        return;
    };
    let candidate = &loaded.candidate;

    let active_intent = work_db.active_merge_intent(work_item_id, pr_url).ok().flatten();
    let owed_conflict = work_db.owed_merge_conflict_fix(work_item_id).ok().flatten();
    let mut resolving_requested = work_db
        .merge_conflict_resolution_requested(work_item_id, pr_url)
        .unwrap_or(false);
    let intent_ended = work_db.merge_intent_ended(work_item_id, pr_url).unwrap_or(false);
    let live_conflict_resolution = work_db
        .active_conflict_resolution_for_work_item(work_item_id)
        .ok()
        .flatten()
        .is_some()
        || work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(false);
    let active_github_intent = work_db
        .get_active_github_merge_intent(work_item_id, pr_url)
        .ok()
        .flatten();
    let active_trunk_intent = work_db.get_active_trunk_merge_intent(work_item_id).ok().flatten();
    let active_ci_remediation = work_db.active_ci_remediation_for_work_item(work_item_id).ok().flatten();
    let owed_actionable = owed_conflict
        .as_ref()
        .is_some_and(|owed| owed.declined_reason.is_none() && owed.stopped_attempt_reason.is_none());

    // Ensure an actionable owed conflict immediately enters `resolving_conflicts`
    // and records `waiting_for_conflict_resolution` without waiting for a sweep.
    if owed_actionable {
        if !resolving_requested
            && boss_work_db::merge_conflict_handoff::start_resolution_for_standing_request(
                work_db,
                work_item_id,
                pr_url,
                None,
            )
        {
            resolving_requested = true;
            publisher
                .publish_work_item_changed(
                    &candidate.product_id,
                    &candidate.work_item_id,
                    "merge_conflict_resolution_requested",
                )
                .await;
        }
        work_db.observe_merge_lifecycle(work_item_id, "deferred", "waiting_for_conflict_resolution");
    } else if resolving_requested && !intent_ended {
        work_db.observe_merge_lifecycle(work_item_id, "deferred", "waiting_for_conflict_resolution");
    }

    // An ended request that still shows `resolving_conflicts` can settle
    // immediately without probing GitHub.
    if resolving_requested && intent_ended {
        host.resume_merge_after_conflict(work_db, publisher, candidate).await;
        return;
    }

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let retry_due = active_intent
        .as_ref()
        .is_none_or(|intent| work_db.merge_retry_due(&intent.id, now).unwrap_or(true));
    let trunk_live_in_queue = active_trunk_intent.as_ref().is_some_and(|trunk| {
        trunk.last_trunk_state.as_deref() != Some(crate::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
    });

    let should_probe_and_reconcile = match trigger {
        MergeFlowTrigger::LeftQueue { reason } => {
            (owed_actionable && !live_conflict_resolution)
                || (resolving_requested && !live_conflict_resolution)
                || (reason.eq_ignore_ascii_case("failed_checks")
                    && active_intent.is_some()
                    && active_github_intent.is_none()
                    && active_ci_remediation.is_none())
        }
        MergeFlowTrigger::DirectMergeFailed { classification } => {
            (classification == "conflict" || owed_actionable || resolving_requested)
                && !live_conflict_resolution
                && owed_conflict
                    .as_ref()
                    .is_none_or(|owed| owed.declined_reason.is_none() && owed.stopped_attempt_reason.is_none())
        }
        MergeFlowTrigger::MergeabilityConflicting => {
            active_intent.is_some()
                && !live_conflict_resolution
                && owed_conflict
                    .as_ref()
                    .is_none_or(|owed| owed.declined_reason.is_none() && owed.stopped_attempt_reason.is_none())
        }
        MergeFlowTrigger::ReadyToSettle => {
            (active_intent.is_some() || resolving_requested)
                && active_github_intent.is_none()
                && !trunk_live_in_queue
                && owed_conflict.is_none()
                && retry_due
        }
        MergeFlowTrigger::RecoveryScan => {
            (owed_actionable && !live_conflict_resolution)
                || (active_intent.is_some()
                    && !live_conflict_resolution
                    && loaded.pr_mergeable_state.as_deref() == Some("conflicting"))
                || (active_intent.is_some()
                    && active_github_intent.is_none()
                    && !trunk_live_in_queue
                    && owed_conflict.is_none()
                    && retry_due
                    && loaded.pr_mergeable_state.as_deref() == Some("mergeable")
                    && loaded.ci_required_state.as_deref() == Some("success"))
        }
    };

    if !should_probe_and_reconcile {
        return;
    }

    let urls = [candidate.pr_url.clone()];
    let sequences = allocate_source_observation_sequences(work_db, &urls);
    let probed = gh_scope(
        callers::MERGE_POLLER_REQUESTED,
        tokio::time::timeout(RECONCILE_ONE_TIMEOUT, services.probe.probe(&candidate.pr_url)),
    )
    .await;
    let probe_result = match probed {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                trigger = trigger.label(),
                %err,
                "merge flow subscriber: PR probe failed; periodic sweep will retry",
            );
            return;
        }
        Err(_) => {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                trigger = trigger.label(),
                "merge flow subscriber: PR probe timed out; periodic sweep will retry",
            );
            return;
        }
    };
    if !accept_observation(work_db, &candidate.pr_url, &sequences) {
        return;
    }

    let mut probe_results = HashMap::new();
    probe_results.insert(candidate.pr_url.clone(), Ok(probe_result));
    let mut outcome = SweepOutcome::default();
    let completion_handler = services.completion_handler.as_deref();
    sweep_one(
        work_db,
        &probe_results,
        &sequences,
        (publisher, "merge_flow_event"),
        SweepHandlers {
            cube_client: services.cube_client.as_deref(),
            completion_handler,
            host: Some(host),
            parked_ids: None,
        },
        candidate,
        &mut outcome,
    )
    .await;

    if outcome.total_transitions() > 0 {
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            trigger = trigger.label(),
            transitions = outcome.total_transitions(),
            conflict_flagged = outcome.conflict_flagged,
            conflict_cleared = outcome.conflict_cleared,
            merged = outcome.merged,
            "merge flow subscriber: acted on merge-flow event",
        );
    }
}
