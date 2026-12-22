//! The experiment arm set one worker launch runs under.
//!
//! Resolved before the prompt is composed, so what the worker is told and what
//! the launch record says come from the same set. The flags crate supplies the
//! pure rules (which experiments are running, which arm a bucket draws); this
//! module supplies the two facts those rules cannot know: the execution's PR
//! family, and whether the execution has launched before.
//!
//! - **First launch.** The arms are drawn from the flags as they are now, by the
//!   family's bucket for each running experiment.
//! - **Later run of an execution that recorded arms.** The stored set is reused,
//!   so the record stays true across a retry, with one change: a key whose
//!   experiment is no longer running becomes `stopped`, whichever arm it held,
//!   and is not treated. A retired (adopted or dropped) experiment's key keeps
//!   its recorded arm because that arm is history. A restarted experiment
//!   stops the old key on retry, leaving completed launches unchanged.
//!   Prompt-placed terse output is also absent on retries, so its old arm
//!   becomes `stopped` on the next launch.
//!   A key that started after the first launch is not added.
//! - **Later run of an execution that recorded no arms** (it launched before the
//!   column existed). Nothing is treated and nothing is added: a run that cannot
//!   be recorded must not be changed.
//!
//! Every failure to read resolves to the empty set, which is untreated and, at
//! worst, records "nothing was running". An experiment never changes a worker on
//! the strength of state this module could not read.

use crate::feature_flags::{ExperimentArmSet, FeatureFlagsStore};
use crate::work::{StoredExperimentArms, WorkDb, WorkExecution, experiment_bucket};

/// The arm set `execution` launches under now, given the driver this launch
/// resolved to (`launch_driver`).
///
/// For driver-scoped experiments, applicability is decided by the PR family's
/// first launched execution's driver (`pr_family_outcomes.first_driver`, or
/// `launch_driver` when this is the family's first launch). A family whose
/// first launch runs on a driver outside an experiment's applicable set
/// records [`crate::feature_flags::ExperimentArm::NotApplicable`] instead of drawing an arm, and
/// later executions in that family inherit the same applicability so mixed
/// multi-driver families stay consistent.
#[cfg(test)]
pub(crate) fn resolve_launch_experiment_arms(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    launch_driver: &str,
) -> ExperimentArmSet {
    resolve_launch_experiment_arms_with_driver(flags, work_db, execution, || {
        Ok::<_, std::convert::Infallible>(launch_driver.to_owned())
    })
    .unwrap_or_else(|never| match never {})
}

/// Like [`resolve_launch_experiment_arms`], but resolves the launch driver
/// lazily — only when this execution has not launched before and its PR family
/// does not already have a recorded `first_driver`.
pub(crate) fn resolve_launch_experiment_arms_with_driver<F, E>(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    resolve_launch_driver: F,
) -> Result<ExperimentArmSet, E>
where
    F: FnOnce() -> Result<String, E>,
{
    let stored = match work_db.stored_experiment_arms(&execution.id) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(
                execution_id = %execution.id,
                error = %format!("{error:#}"),
                "could not read the execution's experiment arms; launching without experiments",
            );
            return Ok(ExperimentArmSet::new());
        }
    };
    match stored {
        StoredExperimentArms::NotLaunched => draw_arms(flags, work_db, execution, resolve_launch_driver),
        StoredExperimentArms::Unrecorded => Ok(ExperimentArmSet::new()),
        StoredExperimentArms::Recorded(text) => match ExperimentArmSet::decode(&text) {
            Ok(mut arms) => {
                flags.stop_experiments_not_running(&mut arms);
                Ok(arms)
            }
            Err(error) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    stored = %text,
                    error = %format!("{error:#}"),
                    "the execution's recorded experiment arms are unreadable; launching without experiments",
                );
                Ok(ExperimentArmSet::new())
            }
        },
    }
}

fn draw_arms<F, E>(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    resolve_launch_driver: F,
) -> Result<ExperimentArmSet, E>
where
    F: FnOnce() -> Result<String, E>,
{
    match work_db.experiment_family_root(execution) {
        Ok(family) => {
            let family_driver = match work_db.experiment_family_first_driver(&family) {
                Ok(Some(driver)) => driver,
                Ok(None) => resolve_launch_driver()?,
                Err(error) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        family_root = %family,
                        error = %format!("{error:#}"),
                        "could not read the PR family's first launch driver; launching without experiments",
                    );
                    return Ok(ExperimentArmSet::new());
                }
            };
            let root_reasoning = match work_db.experiment_family_root_reasoning(&family) {
                Ok(reasoning) => reasoning,
                Err(error) => {
                    tracing::warn!(
                        execution_id = %execution.id,
                        family_root = %family,
                        error = %format!("{error:#}"),
                        "could not read the PR family root's reasoning mode; launching without experiments",
                    );
                    return Ok(ExperimentArmSet::new());
                }
            };
            Ok(flags.resolve_experiment_arms_for_launch(
                &family_driver,
                root_reasoning.map(boss_protocol::ReasoningMode::as_str),
                |key| experiment_bucket(&family, key),
            ))
        }
        Err(error) => {
            tracing::warn!(
                execution_id = %execution.id,
                work_item_id = %execution.work_item_id,
                error = %format!("{error:#}"),
                "could not resolve the execution's PR family; launching without experiments",
            );
            Ok(ExperimentArmSet::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_flags::{
        ExperimentArm, INVESTIGATION_ROUTING_AB_SPLIT_FLAG, INVESTIGATION_ROUTING_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG,
    };
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use crate::work::ExecutionLaunchRecord;
    use boss_work_db_test_support::WorkDbFixtures as _;
    use tempfile::TempDir;

    const KEY: &str = INVESTIGATION_ROUTING_EXPERIMENT;

    fn flags() -> (TempDir, FeatureFlagsStore) {
        let dir = TempDir::new().unwrap();
        let store = FeatureFlagsStore::new(dir.path().join("feature-flags.toml"));
        store.load().unwrap();
        (dir, store)
    }

    fn execution(db: &WorkDb) -> WorkExecution {
        let task = create_test_chore(db, create_product(db), "arms");
        create_ready_chore_execution(db, &task.id)
    }

    /// Record `arms` as `execution`'s first launch, the way the dispatch site does.
    fn launch_on(db: &WorkDb, execution: &WorkExecution, driver: &str, arms: &ExperimentArmSet) {
        let encoded = arms.encode();
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver(driver)
                .model("opus")
                .experiment_arms(&encoded)
                .build(),
        )
        .unwrap();
    }

    fn launch(db: &WorkDb, execution: &WorkExecution, arms: &ExperimentArmSet) {
        launch_on(db, execution, "claude", arms);
    }

    fn resolve(flags: &FeatureFlagsStore, db: &WorkDb, execution: &WorkExecution) -> ExperimentArmSet {
        resolve_launch_experiment_arms(flags, db, execution, "claude")
    }

    fn stored(db: &WorkDb, execution: &WorkExecution) -> ExperimentArmSet {
        match db.stored_experiment_arms(&execution.id).unwrap() {
            StoredExperimentArms::Recorded(text) => ExperimentArmSet::decode(&text).unwrap(),
            other => panic!("expected recorded arms, got {other:?}"),
        }
    }

    fn drawn_arm(execution: &WorkExecution) -> ExperimentArm {
        // A new work item is its own family.
        if experiment_bucket(&execution.work_item_id, KEY) < 50 {
            ExperimentArm::Treatment
        } else {
            ExperimentArm::Control
        }
    }

    #[test]
    fn first_driver_read_failure_does_not_draw_arms_or_resolve_launch_driver() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        flags.set(KEY, true).unwrap();
        db.connect()
            .unwrap()
            .execute_batch("DROP TABLE pr_family_outcomes")
            .unwrap();
        let arms = resolve_launch_experiment_arms_with_driver(&flags, &db, &execution, || {
            Err("a failed first-driver read must not resolve the launch driver")
        })
        .unwrap();
        assert_eq!(arms.encode(), "{}");
    }

    #[test]
    fn a_later_run_keeps_a_retired_experiments_recorded_arm() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        let recorded: ExperimentArmSet = [("worker_autocompact", ExperimentArm::Control)].into_iter().collect();
        launch(&db, &execution, &recorded);
        let arms = resolve(&flags, &db, &execution);
        assert_eq!(arms.get("worker_autocompact"), Some(ExperimentArm::Control));
        assert_eq!(
            stored(&db, &execution).get("worker_autocompact"),
            Some(ExperimentArm::Control)
        );
    }

    #[test]
    fn lean_environment_retry_does_not_join_the_new_version() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        let old = "claude_lean_environment";
        let recorded: ExperimentArmSet = [(old, ExperimentArm::Treatment)].into_iter().collect();
        launch(&db, &execution, &recorded);
        let arms = resolve(&flags, &db, &execution);
        assert_eq!(arms.get(old), Some(ExperimentArm::Stopped));
        assert_eq!(arms.get("claude_lean_environment_v2"), None);
        assert_eq!(stored(&db, &execution), recorded);
    }

    #[test]
    fn dropped_lean_environment_v2_keeps_recorded_arm_on_retry() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        let recorded: ExperimentArmSet = [(
            crate::feature_flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
            ExperimentArm::Treatment,
        )]
        .into_iter()
        .collect();
        launch(&db, &execution, &recorded);
        let arms = resolve(&flags, &db, &execution);
        assert_eq!(
            arms.get(crate::feature_flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(stored(&db, &execution), recorded);
    }

    #[test]
    fn a_retry_stops_retired_prompt_placement_without_rewriting_completed_launches() {
        use crate::feature_flags::TERSE_WORKER_OUTPUT_EXPERIMENT as OLD_KEY;
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let completed = execution(&db);
        let retried = execution(&db);
        let first: ExperimentArmSet = [(OLD_KEY, ExperimentArm::Treatment)].into_iter().collect();
        launch(&db, &completed, &first);
        crate::test_support::force_execution_status_for_test(
            &db,
            &completed.work_item_id,
            boss_protocol::ExecutionStatus::Completed,
        )
        .unwrap();
        launch(&db, &retried, &first);

        let retry = resolve(&flags, &db, &retried);
        assert_eq!(retry.get(OLD_KEY), Some(ExperimentArm::Stopped));
        assert!(!retry.is_treated(OLD_KEY));
        launch(&db, &retried, &retry);
        assert_eq!(stored(&db, &retried).get(OLD_KEY), Some(ExperimentArm::Stopped));
        assert_eq!(stored(&db, &completed).get(OLD_KEY), Some(ExperimentArm::Treatment));
    }

    #[test]
    fn nothing_is_drawn_while_every_experiment_is_off() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        assert!(resolve(&flags, &db, &execution).is_empty());
    }

    #[test]
    fn a_first_launch_draws_its_familys_arm_from_the_live_flags() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        for _ in 0..8 {
            let execution = execution(&db);
            let arms = resolve(&flags, &db, &execution);
            assert_eq!(arms.get(KEY), Some(drawn_arm(&execution)), "{}", execution.work_item_id);
            assert_eq!(arms.is_treated(KEY), drawn_arm(&execution) == ExperimentArm::Treatment);
        }
    }

    #[test]
    fn with_the_split_off_every_first_launch_is_treated() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        for _ in 0..8 {
            let arms = resolve(&flags, &db, &execution(&db));
            assert_eq!(arms.get(KEY), Some(ExperimentArm::Treatment));
        }
    }

    #[test]
    fn the_master_switch_leaves_every_first_launch_untouched() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert!(resolve(&flags, &db, &execution(&db)).is_empty());
    }

    #[test]
    fn a_later_run_reuses_the_stored_arms_whatever_the_flags_say_now() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        let execution = execution(&db);
        let first = resolve(&flags, &db, &execution);
        launch(&db, &execution, &first);

        // Every family treated now, which would flip a control execution.
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(resolve(&flags, &db, &execution), first);
        // And with the split back on.
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, true).unwrap();
        assert_eq!(resolve(&flags, &db, &execution), first);
    }

    #[test]
    fn an_experiment_started_after_the_first_launch_is_not_picked_up() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        let first = resolve(&flags, &db, &execution);
        assert!(first.is_empty());
        launch(&db, &execution, &first);

        flags.set(KEY, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        let later = resolve(&flags, &db, &execution);
        assert!(later.is_empty());
        assert!(!later.is_treated(KEY));
    }

    #[test]
    fn a_later_run_of_an_execution_that_recorded_no_arms_is_not_treated() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        let execution = execution(&db);
        // Launched before arms existed: the four-argument writer records none.
        db.record_execution_launch_config(&execution.id, "claude", "opus", None)
            .unwrap();
        assert!(resolve(&flags, &db, &execution).is_empty());
    }

    #[test]
    fn turning_an_experiment_off_stops_both_arms_of_a_later_run() {
        for arm in [ExperimentArm::Treatment, ExperimentArm::Control] {
            let (_db_dir, db) = open_db();
            let (_flags_dir, flags) = flags();
            flags.set(KEY, true).unwrap();
            let execution = execution(&db);
            let mut first = ExperimentArmSet::new();
            first.insert(KEY, arm);
            launch(&db, &execution, &first);

            flags.set(KEY, false).unwrap();
            let later = resolve(&flags, &db, &execution);
            assert_eq!(later.get(KEY), Some(ExperimentArm::Stopped), "{arm:?} becomes stopped");
            assert!(!later.is_treated(KEY), "a stopped run is not treated");
        }
    }

    #[test]
    fn the_master_switch_stops_a_later_run_too() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        let execution = execution(&db);
        let mut first = ExperimentArmSet::new();
        first.insert(KEY, ExperimentArm::Treatment);
        launch(&db, &execution, &first);

        flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(resolve(&flags, &db, &execution).get(KEY), Some(ExperimentArm::Stopped));
    }

    /// The stop reaches the launch record through the writer. This pins the arm
    /// vocabulary the flags crate encodes against the one the writer accepts, so
    /// the two cannot drift apart without a failing test.
    #[test]
    fn a_stop_is_written_back_to_the_launch_record_in_both_arms() {
        for arm in [ExperimentArm::Treatment, ExperimentArm::Control] {
            let (_db_dir, db) = open_db();
            let (_flags_dir, flags) = flags();
            flags.set(KEY, true).unwrap();
            let execution = execution(&db);
            let mut first = ExperimentArmSet::new();
            first.insert(KEY, arm);
            first.insert("another_experiment", ExperimentArm::Treatment);
            launch(&db, &execution, &first);
            assert_eq!(stored(&db, &execution), first);

            // Both are no longer running: the live experiment is off, and the
            // other is not registered at all.
            flags.set(KEY, false).unwrap();
            let later = resolve(&flags, &db, &execution);
            launch(&db, &execution, &later);

            let recorded = stored(&db, &execution);
            assert_eq!(recorded.get(KEY), Some(ExperimentArm::Stopped), "{arm:?}");
            assert_eq!(recorded.get("another_experiment"), Some(ExperimentArm::Stopped));
        }
    }

    #[test]
    fn every_arm_the_flags_crate_encodes_is_stored_as_written() {
        let (_db_dir, db) = open_db();
        let mut arms = ExperimentArmSet::new();
        for &arm in ExperimentArm::ALL {
            arms.insert(arm.as_str(), arm);
        }
        let execution = execution(&db);
        launch(&db, &execution, &arms);
        assert_eq!(
            db.stored_experiment_arms(&execution.id).unwrap(),
            StoredExperimentArms::Recorded(arms.encode()),
            "the writer keeps the flags crate's canonical text byte for byte"
        );
        assert_eq!(stored(&db, &execution), arms);
    }

    #[test]
    fn unreadable_stored_arms_launch_untreated() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        let execution = execution(&db);
        launch(&db, &execution, &ExperimentArmSet::new());
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET experiment_arms = 'not json' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        assert!(resolve(&flags, &db, &execution).is_empty());
    }

    #[test]
    fn retired_review_keys_are_not_drawn_and_recorded_arms_survive_restarts() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        let execution = execution(&db);
        let keys = [
            crate::feature_flags::DELTA_REREVIEW_EXPERIMENT,
            crate::feature_flags::CODEX_REVIEW_SOL_EXPERIMENT,
        ];
        let fresh = resolve(&flags, &db, &execution);
        for key in keys {
            assert_eq!(fresh.get(key), None);
        }
        let recorded = keys.into_iter().map(|key| (key, ExperimentArm::Control)).collect();
        launch(&db, &execution, &recorded);
        assert_eq!(resolve(&flags, &db, &execution), recorded);
    }

    #[test]
    fn driver_scoped_experiment_records_not_applicable_for_inapplicable_first_launch_and_later_executions() {
        use crate::feature_flags::{INVESTIGATION_ROUTING_AB_SPLIT_FLAG, INVESTIGATION_ROUTING_EXPERIMENT};
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(INVESTIGATION_ROUTING_EXPERIMENT, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        flags
            .set(crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true)
            .unwrap();

        let product = create_product(&db);
        let root = create_test_chore(&db, product, "grok family");
        let first = create_ready_chore_execution(&db, &root.id);

        // First launch on grok: investigation_routing records not_applicable,
        // ci_fix_standard_tier_v2 (all drivers) still draws an arm.
        let first_arms = resolve_launch_experiment_arms(&flags, &db, &first, "grok");
        assert_eq!(
            first_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert!(matches!(
            first_arms.get(crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(ExperimentArm::Treatment | ExperimentArm::Control)
        ));
        launch_on(&db, &first, "grok", &first_arms);

        // A later execution in the same Grok-first family running on Claude
        // (for example a Claude pre-merge review) inherits the family's first
        // driver ("grok") and still records not_applicable.
        let later = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&root.id)
                    .kind(boss_protocol::ExecutionKind::PrReview)
                    .repo_remote_url("git@github.com:o/r.git")
                    .build(),
            )
            .unwrap();
        let later_arms = resolve_launch_experiment_arms(&flags, &db, &later, "claude");
        assert_eq!(
            later_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert_eq!(
            later_arms.get(crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            first_arms.get(crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT)
        );

        // Turning the experiment off and retrying keeps not_applicable.
        flags.set(INVESTIGATION_ROUTING_EXPERIMENT, false).unwrap();
        let retry_arms = resolve_launch_experiment_arms(&flags, &db, &first, "grok");
        assert_eq!(
            retry_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
    }

    #[test]
    fn claude_first_family_keeps_its_arm_on_later_non_claude_executions() {
        use crate::feature_flags::{INVESTIGATION_ROUTING_AB_SPLIT_FLAG, INVESTIGATION_ROUTING_EXPERIMENT};
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(INVESTIGATION_ROUTING_EXPERIMENT, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();

        let product = create_product(&db);
        let root = create_test_chore(&db, product, "claude family");
        let first = create_ready_chore_execution(&db, &root.id);
        let first_arms = resolve_launch_experiment_arms(&flags, &db, &first, "claude");
        assert_eq!(
            first_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        launch_on(&db, &first, "claude", &first_arms);

        // A later Codex execution (e.g. Codex reviewer leaf) in that
        // Claude-first family records the family's arm instead of
        // not_applicable so the family does not become mixed.
        let later = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&root.id)
                    .kind(boss_protocol::ExecutionKind::PrReview)
                    .repo_remote_url("git@github.com:o/r.git")
                    .build(),
            )
            .unwrap();
        let later_arms = resolve_launch_experiment_arms(&flags, &db, &later, "codex");
        assert_eq!(
            later_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
    }

    #[test]
    fn agy_3p_family_is_not_applicable_to_claude_scope_and_enrols_in_unscoped() {
        use crate::feature_flags::{
            BLOCKING_WAITS_AB_SPLIT_FLAG, BLOCKING_WAITS_EXPERIMENT, CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
            INVESTIGATION_ROUTING_AB_SPLIT_FLAG, INVESTIGATION_ROUTING_EXPERIMENT,
        };
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(INVESTIGATION_ROUTING_EXPERIMENT, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        flags.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        flags.set(BLOCKING_WAITS_AB_SPLIT_FLAG, false).unwrap();
        flags.set(CI_FIX_STANDARD_TIER_V2_EXPERIMENT, true).unwrap();

        let product = create_product(&db);
        let root = create_test_chore(&db, product, "agy-3p family");
        let first = create_ready_chore_execution(&db, &root.id);

        // First launch on agy-3p: claude- and (claude, codex)-scoped experiments
        // mark the family not_applicable; unscoped experiments enrol it.
        let first_arms = resolve_launch_experiment_arms(&flags, &db, &first, "agy-3p");
        assert_eq!(
            first_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert_eq!(
            first_arms.get(BLOCKING_WAITS_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert!(matches!(
            first_arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(ExperimentArm::Treatment | ExperimentArm::Control)
        ));
        launch_on(&db, &first, "agy-3p", &first_arms);

        // A later Claude execution in the same agy-3p-first family inherits
        // the family's first driver ("agy-3p") and keeps not_applicable.
        let later = db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&root.id)
                    .kind(boss_protocol::ExecutionKind::PrReview)
                    .repo_remote_url("git@github.com:o/r.git")
                    .build(),
            )
            .unwrap();
        let later_arms = resolve_launch_experiment_arms(&flags, &db, &later, "claude");
        assert_eq!(
            later_arms.get(INVESTIGATION_ROUTING_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert_eq!(
            later_arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            first_arms.get(CI_FIX_STANDARD_TIER_V2_EXPERIMENT)
        );
    }

    #[test]
    fn codex_reasoning_effort_enrols_only_codex_standard_families_and_keeps_family_consistent() {
        use crate::feature_flags::{CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, CODEX_REASONING_EFFORT_EXPERIMENT};
        use crate::work::{FakePrStateChecker, PrOpenState};
        use boss_protocol::{
            CREATED_VIA_CI_FIX_PREFIX, CreateChoreInput, CreateExecutionInput, CreateRevisionInput, ExecutionKind,
            ReasoningMode,
        };

        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
        flags.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();

        let product = create_product(&db);
        let create_root = |name: &str, driver: &str, reasoning: ReasoningMode| {
            db.fixture_chore(
                CreateChoreInput::builder()
                    .product_id(&product)
                    .name(name)
                    .driver(driver)
                    .reasoning(reasoning)
                    .build(),
            )
            .unwrap()
        };
        let create_revision = |parent: &str, name: &str, reasoning: ReasoningMode, created_via: Option<String>| {
            db.fixture_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(parent)
                    .description(name)
                    .name(name)
                    .reasoning(reasoning)
                    .maybe_created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap()
        };
        let open_pr = |task_id: &str| {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/o/r/pull/1' WHERE id = ?1",
                    [task_id],
                )
                .unwrap();
        };

        // 1. Codex + Standard root enrols and keeps the same arm across every execution in the PR family.
        let std_root = create_root("Codex standard task", "codex", ReasoningMode::Standard);
        open_pr(&std_root.id);
        let std_first = create_ready_chore_execution(&db, &std_root.id);
        let std_arms = resolve_launch_experiment_arms(&flags, &db, &std_first, "codex");
        assert_eq!(
            std_arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        launch_on(&db, &std_first, "codex", &std_arms);

        // A revision (even an investigation no-evidence CI fix) or review in that same family inherits the
        // family's arm so the family never becomes mixed.
        let inv_ci_rev = create_revision(
            &std_root.id,
            "No-evidence CI fix",
            ReasoningMode::Investigation,
            Some(format!("{CREATED_VIA_CI_FIX_PREFIX}no-evidence")),
        );
        let inv_ci_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&inv_ci_rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .repo_remote_url("git@github.com:o/r.git")
                    .build(),
            )
            .unwrap();
        assert_eq!(
            resolve_launch_experiment_arms(&flags, &db, &inv_ci_exec, "codex").get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );

        // 2. Codex + Investigation root records not_applicable on its first launch and later revisions.
        let inv_root = create_root("Codex investigation task", "codex", ReasoningMode::Investigation);
        open_pr(&inv_root.id);
        let inv_first = create_ready_chore_execution(&db, &inv_root.id);
        let inv_arms = resolve_launch_experiment_arms(&flags, &db, &inv_first, "codex");
        assert_eq!(
            inv_arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        launch_on(&db, &inv_first, "codex", &inv_arms);

        let inv_followup_rev = create_revision(
            &inv_root.id,
            "Review fix on investigation PR",
            ReasoningMode::Standard,
            None,
        );
        let inv_followup_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&inv_followup_rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .repo_remote_url("git@github.com:o/r.git")
                    .build(),
            )
            .unwrap();
        assert_eq!(
            resolve_launch_experiment_arms(&flags, &db, &inv_followup_exec, "codex")
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );

        // 3. Non-Codex + Standard root records not_applicable (even if a later execution runs on Codex).
        for driver in ["claude", "grok", "agy", "bedrock"] {
            let other_root = create_root(&format!("{driver} standard task"), driver, ReasoningMode::Standard);
            let other_first = create_ready_chore_execution(&db, &other_root.id);
            let other_arms = resolve_launch_experiment_arms(&flags, &db, &other_first, driver);
            assert_eq!(
                other_arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "{driver}"
            );
        }
    }
}
