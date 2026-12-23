//! Engine-host implementations of the services the completion crate calls but
//! does not own: design-doc and attention detection and review-guide validation.
//!
//! Completion decides when a finished run needs each of them; these adapters
//! carry the decision out against the engine's detectors, validators and
//! registry. [`completion_collaborators`] is the one place production and the
//! engine's integration tests assemble them.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use boss_observation_contracts::{AttentionsCreated, AttentionsDetection, DesignDetection};
use boss_pr_review_sources::SourcePacket;
use boss_review_guide::ConciseCheckPolicy;

use crate::completion::{CompletionCollaborators, ReviewGuideValidation};
use crate::durable_liveness::WorkerProcess;
use crate::work::WorkDb;
use crate::{attentions_detector, design_detector, review_guide_validation};

/// The collaborators a production completion handler is built with.
pub fn completion_collaborators() -> CompletionCollaborators {
    let detection = Arc::new(CoreDocDetection);
    CompletionCollaborators::new(
        detection.clone(),
        detection,
        Arc::new(CoreReviewGuideValidation),
        Arc::new(crate::workspace_lease_release::HostOccupancy),
    )
}

/// Host recovery-liveness adapter. The in-memory registry is authoritative
/// while the engine has the worker registered; after a restart or a crash,
/// the durable `work_runs.shell_pid` probe decides whether a survivor remains.
/// A missing process is death however old the run row is; an existing one is
/// only trusted within the pid-reuse window, and is unknown beyond it.
/// Unknown stays unknown — recovery must not turn it into death.
pub struct CoreRecoveryLiveness {
    work_db: Arc<WorkDb>,
    live_states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>,
}

impl CoreRecoveryLiveness {
    pub fn new(work_db: Arc<WorkDb>, live_states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>) -> Self {
        Self { work_db, live_states }
    }
}

impl crate::completion::recovery::RecoveryLivenessProbe for CoreRecoveryLiveness {
    fn recovery_liveness(&self, execution_id: &str) -> crate::completion::recovery::RecoveryWorkerLiveness {
        use crate::completion::recovery::RecoveryWorkerLiveness;

        if self.live_states.is_run_live(execution_id) {
            return RecoveryWorkerLiveness::Alive;
        }
        match crate::durable_liveness::probe_execution_worker(&self.work_db, execution_id) {
            WorkerProcess::Gone { shell_pid } => self.corroborated_death(execution_id, shell_pid),
            // A pid this old may have been recycled by an unrelated process.
            WorkerProcess::Alive { .. } => match crate::durable_liveness::probe_execution_worker_within(
                &self.work_db,
                execution_id,
                crate::work::REDISPATCH_PID_TRUST_SECS,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            ) {
                WorkerProcess::Alive { .. } => RecoveryWorkerLiveness::Alive,
                WorkerProcess::Gone { shell_pid } => self.corroborated_death(execution_id, shell_pid),
                WorkerProcess::Unknown => RecoveryWorkerLiveness::Unknown,
            },
            WorkerProcess::Unknown => RecoveryWorkerLiveness::Unknown,
        }
    }
}

impl CoreRecoveryLiveness {
    /// A `Gone` pid is death only when recent hook activity does not
    /// contradict it, as for the other durable-pid reapers.
    fn corroborated_death(
        &self,
        execution_id: &str,
        shell_pid: i32,
    ) -> crate::completion::recovery::RecoveryWorkerLiveness {
        use crate::completion::recovery::RecoveryWorkerLiveness;

        let Ok(execution) = self.work_db.get_execution(execution_id) else {
            return RecoveryWorkerLiveness::Unknown;
        };
        let (process, _) = crate::durable_liveness::corroborate_against_live_registry(
            WorkerProcess::Gone { shell_pid },
            self.live_states.as_ref(),
            execution_id,
            execution.started_epoch().unwrap_or(0),
            boss_engine_utils::epoch_time::now_epoch_secs(),
        );
        match process {
            WorkerProcess::Alive { .. } => RecoveryWorkerLiveness::Alive,
            WorkerProcess::Gone { .. } => RecoveryWorkerLiveness::Dead,
            WorkerProcess::Unknown => RecoveryWorkerLiveness::Unknown,
        }
    }
}

pub fn recovery_liveness(
    work_db: Arc<WorkDb>,
    live_states: Arc<crate::live_worker_state::LiveWorkerStateRegistry>,
) -> Arc<dyn crate::completion::recovery::RecoveryLivenessProbe> {
    Arc::new(CoreRecoveryLiveness::new(work_db, live_states))
}

/// Design-doc pointer maintenance and attention extraction, delegated to the
/// engine's detectors.
pub struct CoreDocDetection;

#[async_trait]
impl DesignDetection for CoreDocDetection {
    async fn on_task_doc_pr_detected(&self, work_db: &WorkDb, task_id: &str, product_id: &str, pr_url: &str) {
        design_detector::on_task_doc_pr_detected(work_db, task_id, product_id, pr_url).await;
    }

    async fn on_task_doc_pr_merged(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        pr_url: &str,
        base_ref_name: Option<&str>,
    ) {
        design_detector::on_task_doc_pr_merged(work_db, task_id, product_id, pr_url, base_ref_name).await;
    }

    async fn on_design_pr_detected(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        project_id: &str,
        pr_url: &str,
    ) {
        design_detector::on_design_pr_detected(work_db, task_id, product_id, project_id, pr_url).await;
    }

    async fn on_design_pr_merged(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        product_id: &str,
        project_id: &str,
        pr_url: &str,
        base_ref_name: Option<&str>,
    ) {
        design_detector::on_design_pr_merged(work_db, task_id, product_id, project_id, pr_url, base_ref_name).await;
    }
}

#[async_trait]
impl AttentionsDetection for CoreDocDetection {
    async fn reconcile_design_doc_questions(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        project_id: &str,
        pr_url: &str,
        merged: bool,
    ) -> AttentionsCreated {
        attentions_detector::reconcile_design_doc_questions(work_db, task_id, project_id, pr_url, merged).await
    }

    async fn extract_doc_questions_backstop(
        &self,
        work_db: &WorkDb,
        task_id: &str,
        project_id: &str,
        pr_url: &str,
        merged: bool,
    ) -> AttentionsCreated {
        attentions_detector::extract_doc_questions_backstop(work_db, task_id, project_id, pr_url, merged).await
    }

    async fn reconcile_task_followups(
        &self,
        work_db: &WorkDb,
        work_item_id: &str,
        execution_id: &str,
        structured_output_dir: Option<&Path>,
    ) -> AttentionsCreated {
        attentions_detector::reconcile_task_followups(work_db, work_item_id, execution_id, structured_output_dir).await
    }
}

/// Review-guide submissions are validated against the pinned workspace.
pub struct CoreReviewGuideValidation;

impl ReviewGuideValidation for CoreReviewGuideValidation {
    fn validate_at_workspace(
        &self,
        db: &WorkDb,
        execution_id: &str,
        raw: &str,
        packet: &SourcePacket,
        check_policy: ConciseCheckPolicy,
    ) -> Result<boss_review_guide::ValidatedGuide> {
        review_guide_validation::validate_at_workspace(db, execution_id, raw, packet, check_policy)
    }
}

#[cfg(test)]
mod recovery_liveness_tests {
    use super::*;
    use crate::completion::recovery::{RecoveryLivenessProbe, RecoveryWorkerLiveness};
    use crate::live_worker_state::LiveWorkerStateRegistry;
    use crate::test_support::*;

    /// A pid that is guaranteed not to exist: `kill(pid, 0)` returns `ESRCH`.
    fn dead_pid() -> i64 {
        4_194_303
    }

    fn adapter(db: Arc<WorkDb>, states: Arc<LiveWorkerStateRegistry>) -> CoreRecoveryLiveness {
        CoreRecoveryLiveness::new(db, states)
    }

    #[test]
    fn live_registry_slot_is_alive_even_without_a_durable_pid() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = create_ready_chore_execution(&db, work_item_id).id;
        let db = Arc::new(db);
        let states = Arc::new(LiveWorkerStateRegistry::new());
        states.register_spawn(1, &execution_id, "claude", 42, None);

        assert_eq!(
            adapter(db, states).recovery_liveness(&execution_id),
            RecoveryWorkerLiveness::Alive
        );
    }

    #[test]
    fn durable_live_pid_is_alive_after_the_registry_is_lost() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        // A restart drops the in-memory registry. Our own pid is by
        // definition a surviving process.
        let execution_id = create_spawned_execution(&db, &work_item_id, i64::from(std::process::id()));
        let db = Arc::new(db);
        let states = Arc::new(LiveWorkerStateRegistry::new());

        assert_eq!(
            adapter(db, states).recovery_liveness(&execution_id),
            RecoveryWorkerLiveness::Alive
        );
    }

    #[test]
    fn durable_dead_pid_authorizes_recovery_after_a_crash() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = create_spawned_execution(&db, &work_item_id, dead_pid());
        let db = Arc::new(db);
        let states = Arc::new(LiveWorkerStateRegistry::new());

        assert_eq!(
            adapter(db, states).recovery_liveness(&execution_id),
            RecoveryWorkerLiveness::Dead
        );
    }

    #[test]
    fn run_older_than_the_trust_window_is_dead_or_unknown_never_alive() {
        for (pid, expected) in [
            (dead_pid(), RecoveryWorkerLiveness::Dead),
            (i64::from(std::process::id()), RecoveryWorkerLiveness::Unknown),
        ] {
            let (_dir, db) = open_db();
            let product_id = create_product(&db);
            let work_item_id = create_active_chore(&db, &product_id, "test chore");
            let execution_id = create_spawned_execution(&db, &work_item_id, pid);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET created_at = '1', finished_at = NULL WHERE execution_id = ?1",
                    rusqlite::params![execution_id],
                )
                .unwrap();
            let states = Arc::new(LiveWorkerStateRegistry::new());

            assert_eq!(adapter(Arc::new(db), states).recovery_liveness(&execution_id), expected);
        }
    }

    #[test]
    fn missing_durable_pid_stays_unknown_instead_of_becoming_death() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let execution_id = create_ready_chore_execution(&db, work_item_id).id;
        let db = Arc::new(db);
        let states = Arc::new(LiveWorkerStateRegistry::new());

        assert_eq!(
            adapter(db, states).recovery_liveness(&execution_id),
            RecoveryWorkerLiveness::Unknown
        );
    }
    #[tokio::test]
    async fn restarted_handler_recovers_durable_dead_pid_through_poller() {
        use boss_engine_completion::tests::{StubPrDetector, TestHarness, fixture};
        for enabled in [true, false] {
            let workspace = tempfile::tempdir().unwrap();
            let (_dir, db, _, _, execution_id) = fixture(workspace.path());
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET shell_pid = ?1 WHERE execution_id = ?2",
                    rusqlite::params![dead_pid(), execution_id],
                )
                .unwrap();
            let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
                workspace.path().join("flags.toml"),
            ));
            flags.load().unwrap();
            flags.set("pr_inference_recovery_only", enabled).unwrap();
            let states = Arc::new(LiveWorkerStateRegistry::new());
            let TestHarness {
                handler,
                publisher,
                pane,
                ..
            } = TestHarness::new(
                db.clone(),
                StubPrDetector::ok(Some("https://github.com/spinyfin/mono/pull/4242")),
            );
            let handler = handler
                .with_feature_flags(flags)
                .with_live_worker_states(states.clone())
                .with_recovery_liveness(Arc::new(CoreRecoveryLiveness::new(db.clone(), states)))
                .with_max_review_cycles(0);
            crate::merge_poller::run_one_pass(
                &db,
                &boss_observation_contracts::NoopMergeProbe,
                publisher.as_ref(),
                None,
                Some(&handler),
                Some(&crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)),
            )
            .await;
            assert_eq!(
                db.get_execution(&execution_id).unwrap().status,
                boss_protocol::ExecutionStatus::Completed
            );
            assert_eq!(pane.calls.lock().await.len(), 1);
        }
    }

    #[tokio::test]
    async fn poller_keeps_restarted_survivor_with_merged_pr_until_declaration() {
        use boss_engine_completion::tests::{StubPrDetector, TestHarness, fixture};
        for enabled in [true, false] {
            let workspace = tempfile::tempdir().unwrap();
            let (_dir, db, _, _, execution_id) = fixture(workspace.path());
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET shell_pid = ?1 WHERE execution_id = ?2",
                    rusqlite::params![i64::from(std::process::id()), execution_id],
                )
                .unwrap();
            let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
                workspace.path().join("flags.toml"),
            ));
            flags.load().unwrap();
            flags.set("pr_inference_recovery_only", enabled).unwrap();
            let states = Arc::new(LiveWorkerStateRegistry::new());
            let TestHarness {
                handler,
                publisher,
                pane,
                ..
            } = TestHarness::new(
                db.clone(),
                StubPrDetector::ok_status(boss_engine_completion::PrStatus::Merged {
                    url: "https://github.com/spinyfin/mono/pull/4242".into(),
                }),
            );
            let handler = handler
                .with_feature_flags(flags)
                .with_live_worker_states(states.clone())
                .with_recovery_liveness(Arc::new(CoreRecoveryLiveness::new(db.clone(), states)))
                .with_max_review_cycles(0);
            crate::merge_poller::run_one_pass(
                &db,
                &boss_observation_contracts::NoopMergeProbe,
                publisher.as_ref(),
                None,
                Some(&handler),
                Some(&crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)),
            )
            .await;
            assert_eq!(db.get_execution(&execution_id).unwrap().status.is_live(), enabled);
            assert_eq!(pane.calls.lock().await.is_empty(), enabled);
        }
    }
}
