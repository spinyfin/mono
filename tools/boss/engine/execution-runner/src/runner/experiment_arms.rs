//! The experiment arm set one worker launch runs under.
//!
//! Resolved before the prompt is composed, so what the worker is told and what
//! the launch record says come from the same set. The flags crate supplies the
//! pure rules (which experiments are running, which arm a bucket draws); this
//! module supplies the facts those rules cannot know: the execution's PR
//! family, what that family has already recorded, and whether the execution has
//! launched before.
//!
//! - **First launch.** For each experiment running now, the execution records
//!   the arm its PR family already holds. A family is assigned an arm once, in
//!   the work database and before any prompt is composed: turning the split flag
//!   off or on, stopping and restarting the experiment, or launching two
//!   executions at once moves no family. The assignment stands even if the launch
//!   that made it never starts. Only a family that holds
//!   no arm is assigned one, and in a fixed order: a first-launch driver outside
//!   the experiment's applicable drivers records `not_applicable`; a family that
//!   cannot run the treatment records `not_eligible`; otherwise the arm comes
//!   from the family's bucket, or is `unsplit` when a splitting experiment is
//!   treating every family. Applicability and eligibility never read the
//!   bucket, and the bucket reads only the experiment key and the family, so no
//!   arm depends on the driver, product, effort or time of a launch.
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

use std::path::Path;

use crate::feature_flags::{ExperimentArm, ExperimentArmSet, FeatureFlagsStore};
use crate::work::{StoredExperimentArms, WorkDb, WorkExecution, experiment_bucket};

/// Whether a PR family launching from `workspace_path` can run `key`'s
/// treatment at all.
///
/// This is asked once, when the family is first assigned, and before its arm is
/// drawn: a family that cannot run the treatment is enrolled in neither arm and
/// records `not_eligible`. Asking only the treated launches instead would leave
/// the same families counted as control and dropped from treatment, which skews
/// the arms by repository. An experiment with no repository requirement is
/// open to every family.
pub(crate) fn family_eligible(key: &str, workspace_path: &Path, remote_workspace: bool) -> bool {
    match key {
        crate::feature_flags::flags::ci_as_checkleft::KEY => {
            super::prompt::ci_as_checkleft::eligible(workspace_path, remote_workspace)
        }
        _ => true,
    }
}

/// The arm set `execution` launches under now, given the driver this launch
/// resolved to (`launch_driver`).
///
/// For driver-scoped experiments, applicability is decided by the PR family's
/// first launched execution's driver (`pr_family_outcomes.first_driver`, or
/// `launch_driver` when this is the family's first launch). A family whose
/// first launch runs on a driver outside an experiment's applicable set
/// records [`ExperimentArm::NotApplicable`] instead of drawing an arm, and
/// later executions in that family inherit the same applicability so mixed
/// multi-driver families stay consistent. Every family is eligible.
#[cfg(test)]
pub(crate) fn resolve_launch_experiment_arms(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    launch_driver: &str,
) -> ExperimentArmSet {
    resolve_launch_experiment_arms_with_driver(
        flags,
        work_db,
        execution,
        |_| true,
        || Ok::<_, std::convert::Infallible>(launch_driver.to_owned()),
    )
    .unwrap_or_else(|never| match never {})
}

/// Like [`resolve_launch_experiment_arms`], but resolves the launch driver
/// lazily — only when this execution has not launched before and its PR family
/// does not already have a recorded `first_driver` — and asks `eligible`
/// whether the family can run an experiment's treatment (see
/// [`family_eligible`]) when the family is first assigned.
pub(crate) fn resolve_launch_experiment_arms_with_driver<F, E>(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    eligible: impl Fn(&str) -> bool,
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
        StoredExperimentArms::NotLaunched => family_arms(flags, work_db, execution, eligible, resolve_launch_driver),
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

/// The arms an execution's first launch records: what its PR family already
/// holds, and a first assignment for each running experiment it holds none in.
fn family_arms<F, E>(
    flags: &FeatureFlagsStore,
    work_db: &WorkDb,
    execution: &WorkExecution,
    eligible: impl Fn(&str) -> bool,
    resolve_launch_driver: F,
) -> Result<ExperimentArmSet, E>
where
    F: FnOnce() -> Result<String, E>,
{
    match work_db.experiment_family_root(execution) {
        Ok(family) => {
            let durable = flags.is_enabled(
                crate::feature_flags::flags::durable_experiment_family_arms::DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG,
            );
            let held = if durable {
                match work_db.experiment_family_arms(&family) {
                    Ok(held) => held,
                    Err(error) => {
                        tracing::warn!(
                            execution_id = %execution.id,
                            family_root = %family,
                            error = %format!("{error:#}"),
                            "could not read the arms the PR family already holds; launching without experiments",
                        );
                        return Ok(ExperimentArmSet::new());
                    }
                }
            } else {
                Default::default()
            };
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
            let proposed = flags.resolve_family_experiment_arms(
                &family_driver,
                root_reasoning.map(boss_protocol::ReasoningMode::as_str),
                |key| held.get(key).and_then(|arm| ExperimentArm::parse(arm)),
                eligible,
                |key| experiment_bucket(&family, key),
            );
            if !durable {
                return Ok(proposed);
            }
            Ok(settle_family_arms(work_db, execution, &family, &proposed))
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

/// Assign `family` its `proposed` arms and return the arms it holds in those
/// experiments. Where another launch of the family assigned one first, that arm
/// comes back in place of the proposed one, so this launch composes its prompt
/// from the arm the family keeps.
fn settle_family_arms(
    work_db: &WorkDb,
    execution: &WorkExecution,
    family: &str,
    proposed: &ExperimentArmSet,
) -> ExperimentArmSet {
    if proposed.is_empty() {
        return ExperimentArmSet::new();
    }
    let proposal = proposed
        .iter()
        .map(|(key, arm)| (key.to_owned(), arm.as_str().to_owned()))
        .collect();
    match work_db.assign_experiment_family(family, &proposal) {
        Ok(held) => proposed
            .iter()
            .filter_map(|(key, _)| Some((key, ExperimentArm::parse(held.get(key)?)?)))
            .collect(),
        Err(error) => {
            tracing::warn!(
                execution_id = %execution.id,
                family_root = %family,
                error = %format!("{error:#}"),
                "could not store the PR family's experiment arms; launching without experiments",
            );
            ExperimentArmSet::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_flags::{
        INVESTIGATION_ROUTING_AB_SPLIT_FLAG, INVESTIGATION_ROUTING_EXPERIMENT, TOKEN_EXPERIMENTS_FLAG,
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
        let arms = resolve_launch_experiment_arms_with_driver(
            &flags,
            &db,
            &execution,
            |_| true,
            || Err("a failed first-driver read must not resolve the launch driver"),
        )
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

    /// Nothing is randomised while the split is off, so a family first
    /// assigned then is treated without joining the treatment arm.
    #[test]
    fn with_the_split_off_every_first_launch_is_treated_and_in_neither_arm() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        for _ in 0..8 {
            let arms = resolve(&flags, &db, &execution(&db));
            assert_eq!(arms.get(KEY), Some(ExperimentArm::Unsplit));
            assert!(arms.is_treated(KEY));
        }
    }

    /// A family that cannot run the treatment is enrolled in neither arm,
    /// whichever arm its bucket would have drawn, and its later launches keep
    /// that answer even from a workspace that could run it.
    #[test]
    fn a_family_that_cannot_run_the_treatment_records_not_eligible_in_place_of_either_arm() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(SPLIT_KEY, true).unwrap();
        flags.set(KEY, true).unwrap();
        let product = create_product(&db);
        let mut drawn = std::collections::BTreeSet::new();
        for index in 0..24 {
            let root = create_test_chore(&db, &product, format!("ineligible family {index}"));
            let first = create_ready_chore_execution(&db, &root.id);
            drawn.insert(experiment_bucket(&root.id, SPLIT_KEY) < 50);
            let ineligible_here = |key: &str| key != SPLIT_KEY;
            let first_arms = resolve_launch_experiment_arms_with_driver(&flags, &db, &first, ineligible_here, || {
                Ok::<_, std::convert::Infallible>("claude".to_owned())
            })
            .unwrap_or_else(|never| match never {});
            assert_eq!(first_arms.get(SPLIT_KEY), Some(ExperimentArm::NotEligible));
            assert!(!first_arms.is_treated(SPLIT_KEY));
            // Eligibility is per experiment: the other one still draws.
            assert_eq!(first_arms.get(KEY), Some(drawn_arm(&first)));
            launch(&db, &first, &first_arms);

            let later = db
                .create_execution(
                    boss_protocol::CreateExecutionInput::builder()
                        .work_item_id(&root.id)
                        .kind(boss_protocol::ExecutionKind::PrReview)
                        .repo_remote_url("git@github.com:o/r.git")
                        .build(),
                )
                .unwrap();
            let later_arms = resolve(&flags, &db, &later);
            assert_eq!(later_arms.get(SPLIT_KEY), Some(ExperimentArm::NotEligible));
            assert_eq!(later_arms.get(KEY), first_arms.get(KEY));
        }
        assert_eq!(drawn.len(), 2, "the families span both sides of the draw");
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

    /// A second execution of `first`'s PR family that has not launched yet.
    fn later_execution(db: &WorkDb, first: &WorkExecution) -> WorkExecution {
        db.create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&first.work_item_id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .repo_remote_url("git@github.com:o/r.git")
                .build(),
        )
        .unwrap()
    }

    /// Two executions of a new family resolve before either records its launch,
    /// and the split flag moves in between. Both launch under the first arm.
    #[test]
    fn interleaved_first_launches_agree_when_the_split_changes_between_them() {
        for split_first in [true, false] {
            let (_db_dir, db) = open_db();
            let (_flags_dir, flags) = flags();
            flags.set(KEY, true).unwrap();
            for _ in 0..8 {
                let first = execution(&db);
                let second = later_execution(&db, &first);
                flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, split_first).unwrap();
                let first_arms = resolve(&flags, &db, &first);
                flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, !split_first).unwrap();
                let second_arms = resolve(&flags, &db, &second);
                let expected = if split_first {
                    drawn_arm(&first)
                } else {
                    ExperimentArm::Unsplit
                };
                assert_eq!(first_arms.get(KEY), Some(expected));
                assert_eq!(second_arms, first_arms);
                // Recording them in the other order changes nothing.
                launch(&db, &second, &second_arms);
                launch(&db, &first, &first_arms);
                assert_eq!(stored(&db, &first), stored(&db, &second));
            }
        }
    }

    /// The other launch assigns the family after this one read that it holds
    /// nothing: the eligibility question runs exactly in that gap.
    #[test]
    fn a_launch_that_loses_the_race_runs_under_the_arm_that_won() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        let first = execution(&db);
        let drawn = drawn_arm(&first);
        let arms = resolve_launch_experiment_arms_with_driver(
            &flags,
            &db,
            &first,
            |key| {
                db.assign_experiment_family(
                    &first.work_item_id,
                    &[(key.to_owned(), ExperimentArm::Unsplit.as_str().to_owned())].into(),
                )
                .unwrap();
                true
            },
            || Ok::<_, std::convert::Infallible>("claude".to_owned()),
        )
        .unwrap_or_else(|never| match never {});
        assert_ne!(drawn, ExperimentArm::Unsplit);
        assert_eq!(arms.get(KEY), Some(ExperimentArm::Unsplit));
    }

    /// Stop, retry the family's only launch, start again with the split off:
    /// the retried run stays stopped and the family's next launch is still in
    /// the arm it was first assigned.
    #[test]
    fn a_family_returns_to_its_arm_after_a_stop_a_retry_and_a_restart() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        for _ in 0..8 {
            flags.set(KEY, true).unwrap();
            flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, true).unwrap();
            let first = execution(&db);
            let assigned = resolve(&flags, &db, &first);
            launch(&db, &first, &assigned);

            flags.set(KEY, false).unwrap();
            let retried = resolve(&flags, &db, &first);
            launch(&db, &first, &retried);
            assert_eq!(stored(&db, &first).get(KEY), Some(ExperimentArm::Stopped));

            flags.set(KEY, true).unwrap();
            flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
            assert_eq!(resolve(&flags, &db, &later_execution(&db, &first)), assigned);
            assert_eq!(resolve(&flags, &db, &first).get(KEY), Some(ExperimentArm::Stopped));
        }
    }

    #[test]
    fn the_kill_switch_draws_each_launch_from_the_live_flags_again() {
        use crate::feature_flags::flags::durable_experiment_family_arms::DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG;
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(KEY, true).unwrap();
        let first = execution(&db);
        let assigned = resolve(&flags, &db, &first);
        launch(&db, &first, &assigned);
        flags.set(INVESTIGATION_ROUTING_AB_SPLIT_FLAG, false).unwrap();
        let later = later_execution(&db, &first);

        flags.set(DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG, false).unwrap();
        assert_eq!(resolve(&flags, &db, &later).get(KEY), Some(ExperimentArm::Unsplit));
        // The stored assignment is untouched, and applies again with the switch on.
        flags.set(DURABLE_EXPERIMENT_FAMILY_ARMS_FLAG, true).unwrap();
        assert_eq!(resolve(&flags, &db, &later), assigned);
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
            Some(ExperimentArm::Unsplit)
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
            Some(ExperimentArm::Unsplit)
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
            Some(ExperimentArm::Unsplit)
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
            Some(ExperimentArm::Unsplit)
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

    /// The all-driver, splitting experiment the population tests run.
    const SPLIT_KEY: &str = crate::feature_flags::flags::ci_as_checkleft::KEY;

    /// One synthetic PR family: the stratum it sits in and what each of its
    /// launches recorded for [`SPLIT_KEY`], in launch order.
    struct SyntheticFamily {
        driver: &'static str,
        product: &'static str,
        effort: Option<boss_protocol::EffortLevel>,
        root_id: String,
        recorded: Vec<&'static str>,
    }

    impl SyntheticFamily {
        /// Start a family in `product_id` and record its first launch.
        fn start(
            flags: &FeatureFlagsStore,
            db: &WorkDb,
            driver: &'static str,
            (product, product_id): (&'static str, &str),
            effort: Option<boss_protocol::EffortLevel>,
        ) -> Self {
            // Chore names must be unique within a product.
            static SERIAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = create_test_chore(db, product_id, format!("synthetic family {serial}"));
            let first = create_ready_chore_execution(db, &root.id);
            let mut family = Self {
                driver,
                product,
                effort,
                root_id: root.id,
                recorded: Vec::new(),
            };
            family.record_launch(flags, db, &first, driver);
            family
        }

        /// Launch one more execution of the family, on `driver`.
        fn launch_again(&mut self, flags: &FeatureFlagsStore, db: &WorkDb, driver: &'static str) {
            let later = db
                .create_execution(
                    boss_protocol::CreateExecutionInput::builder()
                        .work_item_id(&self.root_id)
                        .kind(boss_protocol::ExecutionKind::PrReview)
                        .repo_remote_url("git@github.com:o/r.git")
                        .build(),
                )
                .unwrap();
            self.record_launch(flags, db, &later, driver);
        }

        fn record_launch(&mut self, flags: &FeatureFlagsStore, db: &WorkDb, execution: &WorkExecution, driver: &str) {
            let arms = resolve_launch_experiment_arms(flags, db, execution, driver);
            db.record_execution_launch(
                &ExecutionLaunchRecord::builder()
                    .execution_id(&execution.id)
                    .driver(driver)
                    .model("opus")
                    .maybe_effort_level(self.effort)
                    .experiment_arms(&arms.encode())
                    .build(),
            )
            .unwrap();
            self.recorded
                .push(arms.get(SPLIT_KEY).map_or("none", ExperimentArm::as_str));
        }

        /// How a readout counts the family: the value every launch agrees on,
        /// or `mixed`.
        fn counted_as(&self) -> &'static str {
            let first = self.recorded[0];
            if self.recorded.iter().all(|arm| *arm == first) {
                first
            } else {
                "mixed"
            }
        }
    }

    /// `(treatment, control)` family counts overall and within each driver,
    /// product and effort stratum.
    fn arm_counts<'a>(
        families: impl IntoIterator<Item = &'a SyntheticFamily>,
    ) -> std::collections::BTreeMap<String, (u32, u32)> {
        let mut counts = std::collections::BTreeMap::new();
        for family in families {
            let strata = [
                "all families".to_owned(),
                format!("driver={}", family.driver),
                format!("product={}", family.product),
                format!(
                    "effort={}",
                    family.effort.map_or("unset", boss_protocol::EffortLevel::as_str)
                ),
            ];
            for stratum in strata {
                let entry: &mut (u32, u32) = counts.entry(stratum).or_default();
                match family.counted_as() {
                    "treatment" => entry.0 += 1,
                    "control" => entry.1 += 1,
                    _ => {}
                }
            }
        }
        counts
    }

    fn render_counts(counts: &std::collections::BTreeMap<String, (u32, u32)>) -> String {
        counts
            .iter()
            .map(|(stratum, (treatment, control))| format!("  {stratum}: treatment {treatment} / control {control}\n"))
            .collect()
    }

    /// Turning the split off (the step that adopts a treatment) and back on
    /// must leave every arm as it was. Families in flight keep the arm of their
    /// first launch, and families that start while nothing is being split join
    /// neither arm, so no driver, product or effort stratum drifts.
    ///
    /// The arrivals during the unsplit window are deliberately concentrated on
    /// one driver, outside the main product and with no effort set: work
    /// drifts that way over time, which is how an assignment that depends on
    /// when a family launched shows up as a skew by driver and product.
    #[test]
    fn turning_the_split_off_and_on_changes_no_arm_in_any_driver_product_or_effort_stratum() {
        let (_db_dir, db) = open_db();
        let (_flags_dir, flags) = flags();
        flags.set(SPLIT_KEY, true).unwrap();
        let split_flag = crate::feature_flags::ab_split_flag_name(SPLIT_KEY);
        let products = ["boss", "isse", "flunge", "appoint"].map(|name| {
            let repo = format!("https://github.com/test/{name}");
            (
                name,
                crate::test_support::create_test_product_with_repo(&db, name, Some(&repo)).id,
            )
        });

        // While the split is on, families start in every stratum.
        let mut in_flight = Vec::new();
        for driver in ["claude", "codex", "agy", "grok"] {
            for &(product, ref product_id) in &products {
                for effort in [
                    None,
                    Some(boss_protocol::EffortLevel::Small),
                    Some(boss_protocol::EffortLevel::Large),
                ] {
                    for _ in 0..4 {
                        in_flight.push(SyntheticFamily::start(
                            &flags,
                            &db,
                            driver,
                            (product, product_id),
                            effort,
                        ));
                    }
                }
            }
        }
        let while_split = arm_counts(&in_flight);
        for family in &in_flight {
            let bucket = experiment_bucket(&family.root_id, SPLIT_KEY);
            let drawn = if bucket < 50 { "treatment" } else { "control" };
            assert_eq!(
                family.recorded,
                [drawn],
                "a split draws the arm from the family's bucket"
            );
        }

        // The split is turned off. Every family in flight launches again, on
        // another driver, and new families arrive.
        flags.set(&split_flag, false).unwrap();
        for family in &mut in_flight {
            family.launch_again(&flags, &db, "claude");
        }
        let mut arrivals = Vec::new();
        for &(product, ref product_id) in &products[1..] {
            for _ in 0..12 {
                arrivals.push(SyntheticFamily::start(&flags, &db, "agy", (product, product_id), None));
            }
        }

        // The split is turned back on, and every family launches once more.
        flags.set(&split_flag, true).unwrap();
        for family in in_flight.iter_mut().chain(&mut arrivals) {
            family.launch_again(&flags, &db, "codex");
        }

        let changed: Vec<String> = in_flight
            .iter()
            .chain(&arrivals)
            .filter(|family| family.counted_as() == "mixed")
            .map(|family| format!("{} {} {:?}", family.driver, family.product, family.recorded))
            .collect();
        let after = arm_counts(in_flight.iter().chain(&arrivals));
        assert!(
            changed.is_empty() && after == while_split,
            "arms moved when the split was turned off and on.\n\
             while split:\n{}after the split was turned off and on:\n{}\
             {} of {} families recorded more than one value, for example {:?}",
            render_counts(&while_split),
            render_counts(&after),
            changed.len(),
            in_flight.len() + arrivals.len(),
            changed.first(),
        );
        for family in &arrivals {
            assert_eq!(
                family.recorded,
                ["unsplit", "unsplit"],
                "a family that starts while nothing is split is treated but in neither arm"
            );
        }
    }

    /// The arm a family with nothing recorded is assigned on its first launch.
    fn first_assignment(
        flags: &FeatureFlagsStore,
        family_root: &str,
        driver: &str,
        eligible: bool,
    ) -> Option<ExperimentArm> {
        flags
            .resolve_family_experiment_arms(
                driver,
                None,
                |_| None,
                |_| eligible,
                |key| experiment_bucket(family_root, key),
            )
            .get(SPLIT_KEY)
    }

    /// Assignment over a large population is balanced within every driver,
    /// product and effort stratum, and within every driver-by-product cell.
    ///
    /// The family ids are fixed, so the counts are the same on every run. Each
    /// stratum must sit within four standard deviations of an even split, which
    /// a fair draw misses about once in sixteen thousand strata.
    #[test]
    fn assignment_over_a_large_population_is_balanced_within_each_driver_product_and_effort_stratum() {
        const DRIVERS: [&str; 4] = ["claude", "codex", "agy", "grok"];
        const PRODUCTS: [&str; 4] = ["boss", "isse", "flunge", "appoint"];
        const EFFORTS: [&str; 4] = ["unset", "small", "medium", "large"];
        // The one product whose repository cannot run the treatment.
        const INELIGIBLE_PRODUCT: &str = "appoint";
        const FAMILIES_PER_CELL: u32 = 500;

        let (_flags_dir, flags) = flags();
        flags.set(SPLIT_KEY, true).unwrap();

        let mut arms: std::collections::BTreeMap<String, (u32, u32)> = std::collections::BTreeMap::new();
        let mut not_eligible: std::collections::BTreeMap<bool, u32> = std::collections::BTreeMap::new();
        let mut serial = 0u32;
        for driver in DRIVERS {
            for product in PRODUCTS {
                for effort in EFFORTS {
                    for _ in 0..FAMILIES_PER_CELL {
                        serial += 1;
                        let family = format!("task_synthetic_{serial:06}");
                        let eligible = product != INELIGIBLE_PRODUCT;
                        let arm = first_assignment(&flags, &family, driver, eligible);
                        // The arm is a function of the family alone: no other
                        // driver would have assigned a different one.
                        for other in DRIVERS {
                            assert_eq!(first_assignment(&flags, &family, other, eligible), arm, "{family}");
                        }
                        if !eligible {
                            assert_eq!(arm, Some(ExperimentArm::NotEligible), "{family}");
                            *not_eligible
                                .entry(experiment_bucket(&family, SPLIT_KEY) < 50)
                                .or_default() += 1;
                            continue;
                        }
                        let strata = [
                            "all families".to_owned(),
                            format!("driver={driver}"),
                            format!("product={product}"),
                            format!("effort={effort}"),
                            format!("driver={driver} product={product}"),
                        ];
                        for stratum in strata {
                            let entry = arms.entry(stratum).or_default();
                            match arm {
                                Some(ExperimentArm::Treatment) => entry.0 += 1,
                                Some(ExperimentArm::Control) => entry.1 += 1,
                                other => panic!("{family} drew {other:?}"),
                            }
                        }
                    }
                }
            }
        }

        let within_four_sigma = |treatment: u32, control: u32| {
            let families = f64::from(treatment + control);
            (f64::from(treatment) - families / 2.0).abs() <= 2.0 * families.sqrt()
        };
        // 1 overall + 4 drivers + 3 eligible products + 4 efforts + 12 cells.
        assert_eq!(arms.len(), 24);
        for (stratum, &(treatment, control)) in &arms {
            assert!(
                within_four_sigma(treatment, control),
                "{stratum} is out of balance: treatment {treatment} / control {control}\n{}",
                render_counts(&arms),
            );
        }
        // Ineligible families leave both arms alike: as many would have drawn
        // treatment as control.
        let (would_be_treatment, would_be_control) = (not_eligible[&true], not_eligible[&false]);
        assert_eq!(
            would_be_treatment + would_be_control,
            FAMILIES_PER_CELL * 16,
            "every family of the ineligible product is not eligible"
        );
        assert!(
            within_four_sigma(would_be_treatment, would_be_control),
            "eligibility removed {would_be_treatment} would-be treatment and {would_be_control} would-be control families",
        );
    }
}
