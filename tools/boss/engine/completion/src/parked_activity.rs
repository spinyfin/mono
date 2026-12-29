//! Connect native task observations and stored questions to worker activity.
use std::sync::Arc;

use boss_engine_live_worker_state::{ParkedActivityEvidence, ParkedActivitySource};
use boss_feature_flags::FeatureFlagsStore;
use boss_work_db::WorkDb;

use crate::background_task::BackgroundTaskScanCache;

pub const FLAG: &str = "native_background_worker_activity";

pub struct NativeParkedActivity {
    work_db: Arc<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
    tasks: Arc<BackgroundTaskScanCache>,
}

impl NativeParkedActivity {
    pub fn new(work_db: Arc<WorkDb>, flags: Arc<FeatureFlagsStore>, tasks: Arc<BackgroundTaskScanCache>) -> Self {
        Self { work_db, flags, tasks }
    }
}

impl ParkedActivitySource for NativeParkedActivity {
    fn evidence(&self, run_id: &str, now: i64) -> Option<ParkedActivityEvidence> {
        if !self.flags.is_enabled(FLAG) {
            return None;
        }
        let open_question = match self.work_db.execution_has_open_operator_question(run_id) {
            Ok(open) => open,
            Err(error) => {
                tracing::warn!(run_id, %error, "could not read parked worker question evidence");
                false
            }
        };
        let open_question = open_question
            || match self.work_db.list_attention_items(run_id) {
                Ok(items) => items.iter().any(crate::worker_signals::is_unresolved_worker_signal),
                Err(error) => {
                    tracing::warn!(run_id, %error, "could not read parked worker signal evidence");
                    false
                }
            };
        Some(ParkedActivityEvidence {
            background_running: self.tasks.has_live_run(run_id, now),
            open_question,
        })
    }

    fn native_background_task_running(&self, run_id: &str, now: i64) -> Option<bool> {
        if !self.flags.is_enabled(FLAG) {
            return None;
        }
        self.tasks.fresh_live_run(run_id, now)
    }
}
