//! Periodic coordinator thread lifecycle pass: clear finished and inactive
//! threads and enforce history retention.
//!
//! The rules live in `boss_coordinator_thread_lifecycle`. This reads the live
//! settings and switches on every pass and hands what was cleared to the
//! caller, which tells connected clients.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_coordinator_thread_lifecycle::{Pass, PassConfig, remove_media, run_pass};
use boss_protocol::CoordinatorThreadSummary;

use crate::feature_flags::{COORDINATOR_THREAD_LIFECYCLE_SWEEP_FLAG, COORDINATOR_THREADS_FLAG, FeatureFlagsStore};
use crate::settings::{
    COORDINATOR_HISTORY_RETENTION_DAYS_SETTING, COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, SettingsStore,
};
use crate::work::WorkDb;

/// Short enough that the fifteen-minute research rule is honoured to within a
/// minute.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

/// What a pass reads and writes.
pub struct ThreadLifecycleSweep {
    pub work_db: Arc<WorkDb>,
    pub settings: Arc<SettingsStore>,
    pub feature_flags: Arc<FeatureFlagsStore>,
    /// Where chat images live; `None` when the engine keeps none.
    pub media_root: Option<PathBuf>,
}

impl crate::sweep_loop::SweepOutcome for Pass {
    fn has_activity(&self) -> bool {
        !self.finished.is_empty() || self.purged.turns > 0
    }

    fn log(&self) {
        tracing::info!(
            finished = self.finished.len(),
            purged_turns = self.purged.turns,
            purged_images = self.purged.orphaned_media.len(),
            "thread-lifecycle sweep: cleared coordinator threads or trimmed history",
        );
    }
}

/// Run a pass every `interval`, passing the threads it cleared to `publish`.
pub fn spawn_loop<P, Fut>(sweep: ThreadLifecycleSweep, interval: Duration, publish: P) -> tokio::task::JoinHandle<()>
where
    P: Fn(Vec<CoordinatorThreadSummary>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let sweep = Arc::new(sweep);
    let publish = Arc::new(publish);
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let sweep = Arc::clone(&sweep);
        let publish = Arc::clone(&publish);
        async move {
            let pass = match crate::work::db_diagnostics::spawn_blocking(move || sweep.run_one_pass()).await {
                Ok(pass) => pass,
                Err(err) => {
                    tracing::warn!(?err, "thread-lifecycle sweep: blocking pass failed to join");
                    Pass::default()
                }
            };
            if !pass.finished.is_empty() {
                publish(pass.finished.clone()).await;
            }
            pass
        }
    })
}

impl ThreadLifecycleSweep {
    /// Run a single pass at the current time.
    pub fn run_one_pass(&self) -> Pass {
        let int = |key, default| self.settings.get_int(key).unwrap_or(default);
        let config = PassConfig::new(
            self.feature_flags.is_enabled(COORDINATOR_THREAD_LIFECYCLE_SWEEP_FLAG),
            self.feature_flags.is_enabled(COORDINATOR_THREADS_FLAG),
            int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, 72),
            int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING, 0),
        );
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX));
        match run_pass(&self.work_db, now_ms, config) {
            Ok(pass) => {
                if let Some(root) = &self.media_root {
                    remove_media(root, &pass.purged.orphaned_media);
                }
                pass
            }
            Err(err) => {
                tracing::warn!(?err, "thread-lifecycle sweep: pass failed; retrying next interval");
                Pass::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};

    #[tokio::test]
    async fn fixture_driver_attributes_blocking_sql_to_the_sweep() {
        let temp = tempfile::tempdir().unwrap();
        let sweep = ThreadLifecycleSweep {
            work_db: Arc::new(WorkDb::open_in_memory().unwrap()),
            settings: Arc::new(SettingsStore::new(temp.path().join("settings.toml"))),
            feature_flags: Arc::new(FeatureFlagsStore::new(temp.path().join("flags.toml"))),
            media_root: None,
        };
        let registry = CallbackRegistry::for_fixtures();
        let handle = registry.sync_scope(|| spawn_loop(sweep, Duration::from_secs(60), |_| async {}));
        let coverage = Arc::new(StatementCoverage::new());
        let driver = FixtureDriver::new(registry.clone(), coverage);
        let registration = registry
            .registrations()
            .into_iter()
            .next()
            .expect("thread-lifecycle sweep registered");
        let completion = driver.invoke(registration.id()).await.unwrap();
        assert!(
            completion.statement_count > 0,
            "awaited blocking work must attribute SQL to the sweep registration"
        );
        handle.abort();
    }
}
