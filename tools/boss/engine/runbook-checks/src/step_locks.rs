//! Per-step ordering of check observations and their writes.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

type StepLock = Arc<Mutex<u64>>;

/// Serializes evaluation and persistence per `(run_id, step_id)`, so an older
/// observation is never written after a newer one.
///
/// The guarded value counts the observations written for the step. A caller
/// holding an earlier count knows its observation has been superseded.
#[derive(Default)]
pub(crate) struct StepLocks {
    steps: Mutex<HashMap<(String, String), StepLock>>,
}

impl StepLocks {
    pub(crate) async fn lock(&self, run_id: &str, step_id: &str) -> OwnedMutexGuard<u64> {
        let step = self
            .steps
            .lock()
            .await
            .entry((run_id.to_owned(), step_id.to_owned()))
            .or_default()
            .clone();
        step.lock_owned().await
    }
}
