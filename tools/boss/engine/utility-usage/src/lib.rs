//! Records each utility-model response in the utility-call usage ledger.
//!
//! [`metered`] wraps the engine's utility provider at startup. Every call
//! resolved through the wrapper reports the provider's usage to a
//! [`LedgerUsageSink`], which names the owning task and experiment arms and
//! writes one `utility_call_usage` row. Cost reports read that ledger, so this
//! crate only has to get each response into it once.
//!
//! The `utility_call_usage_recording` flag (default on) is read on every
//! response, so turning it off stops recording without a restart.

use std::sync::{Arc, Weak};

use anyhow::Result;
pub use boss_claude_client::ReportedUsage;
use boss_engine_utility_model::{
    HaikuSwitchUtilityModel, MeteredCall, MeteredUtilityModel, UtilityAttribution, UtilityModel, UtilityTask,
    UtilityUsageSink,
};
use boss_feature_flags::{
    FeatureFlagsStore, UTILITY_CALL_USAGE_RECORDING_FLAG, UTILITY_HAIKU_5_5_FLAG, UTILITY_SONNET_5_6_FLAG,
};
use boss_work_db::StoredExperimentArms;
use boss_work_db::WorkDb;
use boss_work_db::utility_call_usage::UtilityCallUsageInput;

#[cfg(test)]
mod tests;

/// `inner`, with every call it resolves recorded in `work_db`'s usage ledger,
/// the `utility_haiku_5_5` flag applied to its Haiku model, and the
/// `utility_sonnet_5_6` flag applied to `PaneSummary` only.
///
/// The sink holds a [`Weak`] so the process-wide [`boss_engine_utility_model::install`]
/// cell (first winner, never replaced) cannot keep a dropped engine's database
/// connection and page cache alive. Production keeps the engine for the process
/// lifetime; in-process fixtures drop theirs while the cell still holds the wrapper.
pub fn metered(
    inner: Arc<dyn UtilityModel>,
    work_db: Arc<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
) -> Arc<dyn UtilityModel> {
    let haiku_flags = flags.clone();
    let sonnet_flags = flags.clone();
    let inner = Arc::new(
        HaikuSwitchUtilityModel::new(inner, move || haiku_flags.is_enabled(UTILITY_HAIKU_5_5_FLAG))
            .with_pane_summary_switch(move || sonnet_flags.is_enabled(UTILITY_SONNET_5_6_FLAG)),
    );
    Arc::new(MeteredUtilityModel::new(
        inner,
        Arc::new(LedgerUsageSink {
            work_db: Arc::downgrade(&work_db),
            flags,
        }),
    ))
}

/// The [`UtilityUsageSink`] backed by the ledger.
pub struct LedgerUsageSink {
    work_db: Weak<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
}

impl std::fmt::Debug for LedgerUsageSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LedgerUsageSink")
    }
}

/// Whether usage is being recorded. The one gate for every write to the ledger.
fn recording_enabled(flags: &FeatureFlagsStore) -> bool {
    flags.is_enabled(UTILITY_CALL_USAGE_RECORDING_FLAG)
}

/// Whose spend a call is. Recorded on the row, so later retries and retention
/// sweeps cannot move it.
#[derive(Clone, Default)]
struct RowAttribution {
    owner_task_id: Option<String>,
    source_execution_id: Option<String>,
    experiment_arms: Option<String>,
}

/// What identifies one ledger row, besides its task and token counts.
struct UsageRow<'a> {
    provider: &'a str,
    call_id: String,
    model: String,
    attribution: RowAttribution,
}

impl LedgerUsageSink {
    fn resolve(&self, work_db: &WorkDb, attribution: &UtilityAttribution) -> RowAttribution {
        let mut owner = attribution.owner_task_id.clone();
        let mut arms = attribution.experiment_arms.clone();
        if let Some(execution_id) = attribution.source_execution_id.as_deref() {
            if owner.is_none() {
                match work_db.get_execution(execution_id) {
                    Ok(execution) => {
                        owner = Some(
                            execution
                                .owning_task_id
                                .unwrap_or_else(|| work_db.owning_work_item_id(&execution.work_item_id)),
                        );
                    }
                    Err(error) => tracing::warn!(execution_id, ?error, "utility usage: no owning task for execution"),
                }
            }
            if arms.is_none() {
                match work_db.stored_experiment_arms(execution_id) {
                    Ok(StoredExperimentArms::Recorded(recorded)) => arms = Some(recorded),
                    Ok(StoredExperimentArms::NotLaunched | StoredExperimentArms::Unrecorded) => {}
                    Err(error) => tracing::warn!(execution_id, ?error, "utility usage: experiment arms unreadable"),
                }
            }
        }
        if owner.is_none()
            && let Some(pr_url) = attribution.pr_url.as_deref()
        {
            match work_db.task_owning_pr(pr_url) {
                Ok(task) => owner = task,
                Err(error) => tracing::warn!(pr_url, ?error, "utility usage: no owning task for PR"),
            }
        }
        RowAttribution {
            owner_task_id: owner,
            source_execution_id: attribution.source_execution_id.clone(),
            experiment_arms: arms,
        }
    }

    fn try_record(&self, call: MeteredCall<'_>, usage: &ReportedUsage) -> Result<()> {
        let Some(work_db) = self.work_db.upgrade() else {
            return Ok(());
        };
        let attribution = self.resolve(&work_db, call.attribution);
        // A response without an id cannot be deduplicated; it is still one
        // billed response, so it gets an id of its own.
        let call_id = usage
            .response_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("unidentified-{}", uuid::Uuid::new_v4()));
        let model = usage
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .unwrap_or_else(|| call.requested_model.to_owned());
        let row = UsageRow {
            provider: call.provider,
            call_id,
            model,
            attribution,
        };
        write_usage_row(&work_db, call.task, usage, row)
    }
}

fn write_usage_row(work_db: &WorkDb, task: UtilityTask, usage: &ReportedUsage, row: UsageRow<'_>) -> Result<()> {
    let input = UtilityCallUsageInput::builder()
        .call_id(row.call_id)
        .utility_task(task.slug())
        .provider(row.provider)
        .model(row.model)
        .created_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
        .maybe_input_tokens(usage.input_tokens)
        .maybe_output_tokens(usage.output_tokens)
        .maybe_cache_read_tokens(usage.cache_read_tokens)
        .maybe_cache_creation_tokens(usage.cache_creation_tokens)
        .maybe_cache_creation_5m_tokens(usage.cache_creation_5m_tokens)
        .maybe_cache_creation_1h_tokens(usage.cache_creation_1h_tokens)
        .maybe_owner_task_id(row.attribution.owner_task_id)
        .maybe_source_execution_id(row.attribution.source_execution_id)
        .maybe_experiment_arms(row.attribution.experiment_arms)
        .build();
    work_db.record_utility_call_usage(&input)?;
    Ok(())
}

/// Record observed model calls from a short propose-agent run in `work_db`'s
/// utility-call usage ledger, honoring `utility_call_usage_recording`.
pub fn record_propose_agent_usage(
    work_db: &WorkDb,
    flags: &FeatureFlagsStore,
    task: UtilityTask,
    owner_task_id: Option<&str>,
    calls: &[ReportedUsage],
) {
    if !recording_enabled(flags) {
        return;
    }
    let attribution = RowAttribution {
        owner_task_id: owner_task_id.filter(|id| !id.is_empty()).map(str::to_owned),
        ..RowAttribution::default()
    };
    for usage in calls {
        let Some(call_id) = usage.response_id.as_deref().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(resolved_model) = usage.model.as_deref().filter(|m| !m.is_empty()) else {
            tracing::warn!(
                utility_task = task.slug(),
                call_id,
                "propose-agent usage: skipping assistant record without a resolved model"
            );
            continue;
        };
        let row = UsageRow {
            provider: "anthropic",
            call_id: call_id.to_owned(),
            model: resolved_model.to_owned(),
            attribution: attribution.clone(),
        };
        if let Err(error) = write_usage_row(work_db, task, usage, row) {
            tracing::warn!(
                utility_task = task.slug(),
                call_id,
                ?error,
                "propose-agent usage: could not record call tokens"
            );
        }
    }
}

impl UtilityUsageSink for LedgerUsageSink {
    fn record(&self, call: MeteredCall<'_>, usage: &ReportedUsage) {
        if !recording_enabled(&self.flags) {
            return;
        }
        if let Err(error) = self.try_record(call, usage) {
            tracing::warn!(
                utility_task = call.task.slug(),
                ?error,
                "utility usage: could not record the call's tokens"
            );
        }
    }
}
