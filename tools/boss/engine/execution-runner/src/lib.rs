//! Worker execution implementation, isolated from engine orchestration.

mod runner;
pub use boss_execution_contracts::REVIEW_GUIDE_DRIVER;
pub use pane_spawn::PaneSpawnRunner;
pub use pane_spawn::{install_boss_event_to_stable_bin, resolve_boss_event_binary};
pub use prompt::designated_output_kind;
pub use runner::{pane_spawn, work_item};
use runner::{prompt, worker_spawn};
pub use runner::{spawn_confirmation, spawn_launch_limits};
pub use work_item::{task_bound_pr_url, work_item_name, work_item_task_kind};
pub use worker_spawn::{ComposedWorkerSpawn, WorkerSpawnOpts, compose_worker_spawn, render_batch_supervisor_prompt};

/// Thin wrappers over crate-internal helpers so engine-level tests can drive
/// them without widening the runner's production API.
#[cfg(any(test, feature = "test-support"))]
pub mod test_exports {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    pub fn assemble_worker_command(priority: &str, worker_bin_dir: &Path, plan: &crate::driver::SpawnPlan) -> String {
        crate::pane_spawn::assemble_worker_command(priority, worker_bin_dir, plan)
    }

    pub fn ensure_worker_bin_dir_for_engine(
        settings_dir: &Path,
        workspace_path: &Path,
        engine_path: &Path,
    ) -> Option<PathBuf> {
        crate::pane_spawn::ensure_worker_bin_dir_for_engine(settings_dir, workspace_path, engine_path)
    }

    pub async fn capture_shows_driver_ready(
        tmux: &boss_tmux::Tmux,
        session: &str,
        spec: Option<&boss_protocol::PaneMonitorSpec>,
        snapshot: &std::sync::Mutex<String>,
    ) -> bool {
        crate::pane_spawn::capture_shows_driver_ready(tmux, session, spec, snapshot).await
    }

    pub fn followup_pr_backlink(
        task_kind: &boss_protocol::TaskKind,
        created_via: &str,
        origin_pr_number: Option<i64>,
        repo_remote_url: &str,
    ) -> anyhow::Result<Option<String>> {
        crate::work_item::followup_pr_backlink(task_kind, created_via, origin_pr_number, repo_remote_url)
    }

    pub async fn confirm_spawn_started<Ready, ReadyFut, Started, StartedFut>(
        driver_name: &str,
        run_id: &str,
        composer_timeout: Duration,
        turn_timeout: Duration,
        poll: Duration,
        composer_ready: Ready,
        turn_started: Started,
    ) -> anyhow::Result<()>
    where
        Ready: FnMut() -> ReadyFut,
        ReadyFut: std::future::Future<Output = bool>,
        Started: FnMut() -> StartedFut,
        StartedFut: std::future::Future<Output = bool>,
    {
        crate::spawn_confirmation::confirm_spawn_started(
            driver_name,
            run_id,
            composer_timeout,
            turn_timeout,
            poll,
            composer_ready,
            turn_started,
        )
        .await
    }

    pub async fn confirm_local_spawn(
        tmux_host: &crate::host::TmuxWorkerHost,
        driver: &dyn crate::driver::AgentDriver,
        live_states: Option<&dyn crate::host::DriverSignals>,
        work_db: &crate::work::WorkDb,
        run_id: &str,
        workspace_path: &Path,
    ) -> anyhow::Result<()> {
        crate::pane_spawn::confirm_local_spawn(
            tmux_host,
            driver,
            live_states,
            work_db,
            run_id,
            workspace_path,
            crate::pane_spawn::SpawnConfirmBounds {
                composer_timeout: Duration::from_millis(40),
                launcher_timeout: Duration::from_millis(40),
                turn_timeout: Duration::from_millis(40),
                prompt: crate::spawn_confirmation::PromptSubmitPolicy {
                    delivery_timeout: Duration::from_millis(20),
                    confirm_timeout: Duration::from_millis(20),
                    retries: 0,
                    poll: Duration::from_millis(5),
                },
            },
        )
        .await
    }
}

pub use boss_execution_contracts::{ExecutionRunner, RunAttention, RunOutcome, RunWaitState};

pub use boss_worker_settings::answer_agent;
pub use boss_worker_settings::automation_triage;
pub use boss_worker_settings::ci_failure;
pub mod host;
use boss_worker_settings::operator_question;
pub use boss_worker_settings::progression_agent;
pub use boss_worker_settings::prompt_fragments;
pub mod repo_guidance;
use boss_engine_planner_validation::breakdown;
use boss_engine_storage_values::audit_text;
pub use boss_worker_settings::worker_prompt as worker_setup;
pub mod boss_construct_scan;
pub mod execution_bookmark_recovery;
pub mod supersession_scan;
use boss_ci_log_reader as ci_log_reader;
use boss_conflict_diagnosis as conflict_diagnosis;
use boss_engine_driver as driver;
use boss_engine_effort as effort;
use boss_engine_storage_values::attention_kinds as attention_lifecycle;
use boss_engine_storage_values::ci_contract as queue_ci_contract;
use boss_engine_structured_output as structured_output;
use boss_engine_utility_model as utility_model;
use boss_feature_flags as feature_flags;
use boss_pane_summary as pane_summary;
use boss_pr_review as pr_review;
use boss_pr_template as pr_template;
use boss_work_db::{deferred_scope, work_dependencies};
pub use boss_worker_settings::turn_end_wording;

/// Production storage. Unit tests also re-export helpers from the small
/// `work-db-test-support` crate so they share the production [`boss_work_db::WorkDb`]
/// type. The compatibility `runner_test_support` library still aliases the
/// legacy `work_db_test_support` variant.
mod work {
    pub use boss_work_db::*;
    #[cfg(test)]
    pub use boss_work_db_test_support as test_support;
    #[cfg(test)]
    pub use boss_work_db_test_support::FakePrStateChecker;
}

#[cfg(test)]
use boss_work_db_test_support as test_support;

#[cfg(test)]
use boss_prose_vocabulary as prose_vocabulary;

pub use worker_spawn::application::remote_launch_options;

pub use runner::pane_spawn::launch_experiment_directives;
