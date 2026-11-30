//! Global dispatch outage bookkeeping for host selection: classify a refused
//! selection as global, fold it into the outage record, and end the record on
//! the first dispatch that claims a host. See `tools/boss/docs/dispatch-outage.md`.
//! Part of the `coordinator` module split; see [`super`] for the struct.
use super::execution::HostSelectionFailure;
use super::*;

/// "13 minutes ago"-style phrase for an outage instant, from the shared
/// relative-time helper; `"just now"` when the instant is not in the past.
/// The banner title and `bossctl` both render the outage start with it.
pub fn outage_elapsed_phrase(epoch_secs: i64, now_epoch_secs: i64) -> String {
    boss_engine_utils::iso8601::format_elapsed_ago(epoch_secs, now_epoch_secs).unwrap_or_else(|| "just now".to_owned())
}

impl ExecutionCoordinator {
    /// Per-host exclusions when a refused selection found every registered
    /// host excluded for an item-independent reason (see
    /// [`classify_host_exclusions`]); `None` for an ordinary per-item refusal.
    pub(super) fn global_host_exclusions(&self, registry: &[Host]) -> Option<Vec<DispatchOutageHostExclusion>> {
        classify_host_exclusions(registry)
    }

    /// Fold a refused host selection into the global dispatch outage record
    /// when it was a global refusal, before the refusal's own event is written
    /// so that event can name the outage it joined. The per-item failure
    /// handling that follows is unchanged: each item keeps its own retry, and
    /// this only adds the aggregate that makes the outage visible.
    pub(super) fn fold_dispatch_refusal(
        &self,
        execution: &WorkExecution,
        err: &anyhow::Error,
    ) -> Option<GlobalRefusal> {
        let exclusions = err
            .downcast_ref::<HostSelectionFailure>()
            .and_then(|failure| failure.global_exclusions.clone())?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let recorded =
            self.dispatch_outage
                .fold_refusal(exclusions.clone(), &execution.work_item_id, &execution.id, now);
        Some(GlobalRefusal {
            exclusions,
            recorded,
            work_item_id: execution.work_item_id.clone(),
            execution_id: execution.id.clone(),
        })
    }

    /// After the refusal's `host_selected` event is written: announce the
    /// outage if this refusal started it.
    pub(super) async fn announce_dispatch_outage(&self, refusal: &GlobalRefusal) {
        if refusal.recorded.effect != RefusalEffect::Started {
            return;
        }
        tracing::error!(
            execution_id = %refusal.execution_id,
            work_item_id = %refusal.work_item_id,
            hosts = %refusal
                .exclusions
                .iter()
                .map(|exclusion| format!("{}: {}", exclusion.host_id, exclusion.reason))
                .collect::<Vec<_>>()
                .join("; "),
            "dispatch outage started: every host is excluded, so no new worker can start",
        );
        self.dispatch_events.emit(outage_started_event(refusal)).await;
    }

    /// A dispatch just claimed a host. If a global outage was active, that
    /// is the recovery: record how long it lasted. Recovery is measured by
    /// this launch, never by a flag clearing.
    pub(super) async fn record_dispatch_claim(&self, execution: &WorkExecution, host_id: &str) {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let Some(resolved) = self.dispatch_outage.record_claim(now) else {
            return;
        };
        tracing::info!(
            execution_id = %execution.id,
            host_id,
            duration_secs = resolved.duration_secs,
            refused_attempts = resolved.outage.refused_attempts,
            refused_work_items = resolved.outage.refused_work_items,
            "dispatch outage ended: a new dispatch claimed a host",
        );
        self.dispatch_events
            .emit(
                DispatchEvent::new(Stage::DispatchOutageRecovered, DispatchOutcome::Ok, "engine")
                    .with_work_item(&execution.work_item_id)
                    .with_details(serde_json::json!({
                        "started_epoch_s": resolved.outage.started_epoch_s,
                        "recovered_epoch_s": resolved.recovered_epoch_s,
                        "duration_secs": resolved.duration_secs,
                        "refused_attempts": resolved.outage.refused_attempts,
                        "refused_work_items": resolved.outage.refused_work_items,
                        "host_exclusions": resolved.outage.host_exclusions,
                        "claimed_by_execution_id": execution.id,
                        "claimed_host_id": host_id,
                    })),
            )
            .await;
    }
}

/// A refusal folded into the outage record, kept to build its events.
pub(super) struct GlobalRefusal {
    exclusions: Vec<DispatchOutageHostExclusion>,
    recorded: RecordedRefusal,
    work_item_id: String,
    execution_id: String,
}

impl GlobalRefusal {
    /// `details` of the refusal's `host_selected` error event. It names the
    /// outage it joined by start time, so a replay does not depend on the
    /// order concurrent dispatchers wrote their events in.
    pub(super) fn refusal_details(&self) -> serde_json::Value {
        serde_json::json!({
            "reason": "no_eligible_host",
            "global_outage": true,
            "outage_started_epoch_s": self.recorded.outage_started_epoch_s,
            "host_exclusions": self.exclusions,
        })
    }
}

fn outage_started_event(refusal: &GlobalRefusal) -> DispatchEvent {
    DispatchEvent::new(Stage::DispatchOutageStarted, DispatchOutcome::Error, "engine")
        .with_work_item(&refusal.work_item_id)
        .with_details(serde_json::json!({
            "started_epoch_s": refusal.recorded.outage_started_epoch_s,
            "triggering_execution_id": refusal.execution_id,
            "host_exclusions": refusal.exclusions,
        }))
}
