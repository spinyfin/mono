//! Launch-time decisions. Readers consume these facts rather than interpreting arms.
use crate::feature_flags::{ExperimentArm, ExperimentArmSet};
use crate::work::{TreatmentApplication, TreatmentApplications};

pub(crate) fn initial(arms: &ExperimentArmSet) -> TreatmentApplications {
    arms.iter()
        .map(|(key, arm)| {
            let retired = crate::feature_flags::retired_experiment(key).map(|retired| match retired.outcome {
                crate::feature_flags::RetiredExperimentOutcome::Adopted => "retired_adopted_unconditionally",
                crate::feature_flags::RetiredExperimentOutcome::Dropped => "retired_dropped",
                crate::feature_flags::RetiredExperimentOutcome::Restarted => "retired_restarted",
            });
            let reason = retired.unwrap_or(match arm {
                ExperimentArm::Control => "control",
                ExperimentArm::Stopped => "stopped",
                ExperimentArm::NotApplicable => "driver_not_applicable",
                ExperimentArm::NotEligible => "not_eligible",
                ExperimentArm::Treatment | ExperimentArm::Unsplit => match key {
                    crate::feature_flags::REVISION_GATE_BAR_EXPERIMENT
                    | crate::feature_flags::MIN_REVIEW_CHANGED_LINES_EXPERIMENT => "not_a_launch_phase_treatment",
                    crate::feature_flags::POST_MERGE_REVIEW_SLIM_EXPERIMENT
                    | crate::feature_flags::POST_MERGE_REVIEW_SONNET_EXPERIMENT => "review_role",
                    crate::feature_flags::REVIEW_GUIDE_WHEN_READY_EXPERIMENT
                    | crate::feature_flags::CI_FIX_STANDARD_TIER_V2_EXPERIMENT
                    | crate::feature_flags::CI_FIX_DETAILED_BRIEF_EXPERIMENT
                    | crate::feature_flags::INVESTIGATION_ROUTING_EXPERIMENT => "worker_kind",
                    _ => "no_launch_treatment",
                },
            });
            (key.to_owned(), TreatmentApplication::not_applied(reason))
        })
        .collect()
}

/// Remote callers without a flags store do not apply assignment-driven
/// treatments. Retain existing assignments as evidence of that exclusion,
/// without changing the launch arms used by family accounting.
pub(crate) fn for_launch(
    db: &crate::work::WorkDb,
    execution_id: &str,
    arms: &ExperimentArmSet,
    unconfigured_remote: bool,
) -> anyhow::Result<(Option<String>, TreatmentApplications)> {
    if !unconfigured_remote {
        let missing_evidence = if arms.is_empty() {
            match db.stored_experiment_arms(execution_id) {
                Ok(crate::work::StoredExperimentArms::Unrecorded) => true,
                Ok(_) => false,
                Err(error) => {
                    tracing::warn!(
                        execution_id,
                        error = %format!("{error:#}"),
                        "could not read stored experiment arms for launch evidence; recording arms as missing",
                    );
                    true
                }
            }
        } else {
            false
        };
        return Ok(((!missing_evidence).then(|| arms.encode()), initial(arms)));
    }
    match db.stored_experiment_arms(execution_id)? {
        crate::work::StoredExperimentArms::Recorded(text) => {
            let stored = ExperimentArmSet::decode(&text)?;
            let mut applications = initial(&stored);
            for (key, arm) in stored.iter() {
                if arm.is_treated() && !crate::feature_flags::is_retired_experiment(key) {
                    applications.insert(
                        key.to_owned(),
                        TreatmentApplication::not_applied("launch_experiments_unconfigured"),
                    );
                }
            }
            Ok((Some(text), applications))
        }
        crate::work::StoredExperimentArms::NotLaunched | crate::work::StoredExperimentArms::Unrecorded => {
            Ok((None, Default::default()))
        }
    }
}

pub(crate) fn decision(
    applications: &mut TreatmentApplications,
    key: &str,
    applied: bool,
    channel: Option<&str>,
    reason: &str,
) {
    if let Some(outcome) = applications.get_mut(key) {
        // Preserve assignment-level exclusions. Only treated families reach gates.
        if matches!(outcome, TreatmentApplication::NotApplied { reason } if matches!(reason.as_str(), "control" | "stopped" | "driver_not_applicable" | "not_eligible"))
        {
            return;
        }
        if !applied
            && matches!(outcome, TreatmentApplication::NotApplied { reason } if reason == "launch_experiments_unconfigured")
        {
            return;
        }
        *outcome = if applied {
            TreatmentApplication::applied(channel)
        } else {
            TreatmentApplication::not_applied(reason)
        };
    }
}

/// Remote launchers currently use the default launch options, regardless of arms.
pub fn remote_launch_options(applications: &mut TreatmentApplications) {
    decision(
        applications,
        crate::feature_flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        false,
        None,
        "remote_launch_options_unsupported",
    );
    // Claude's prompt directive is applied during composition; Codex's option
    // cannot be applied by the remote launcher.
    if !applications
        .get(crate::feature_flags::BLOCKING_WAITS_EXPERIMENT)
        .is_some_and(TreatmentApplication::is_applied)
    {
        decision(
            applications,
            crate::feature_flags::BLOCKING_WAITS_EXPERIMENT,
            false,
            None,
            "remote_launch_options_unsupported",
        );
    }
    // The tool-guard scripts are never shipped to a remote host.
    decision(
        applications,
        crate::feature_flags::RANGED_READS_EXPERIMENT,
        false,
        None,
        "remote_launch_options_unsupported",
    );
    decision(
        applications,
        crate::feature_flags::CI_WATCH_GUARD_EXPERIMENT,
        false,
        None,
        "remote_launch_options_unsupported",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_flags::{
        BLOCKING_WAITS_EXPERIMENT, CI_WATCH_GUARD_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        RANGED_READS_EXPERIMENT,
    };

    #[test]
    fn legacy_assignment_stays_unknown_on_a_recorded_local_launch() {
        use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
        let (_dir, db) = open_db();
        let task = create_test_chore(&db, create_product(&db), "Legacy evidence");
        let execution = create_ready_chore_execution(&db, &task.id);
        db.record_execution_launch_config(&execution.id, "claude", "opus", None)
            .unwrap();
        let (arms, outcomes) = for_launch(&db, &execution.id, &ExperimentArmSet::new(), false).unwrap();
        assert_eq!(arms, None);
        assert!(outcomes.is_empty());
    }

    #[test]
    fn stored_arms_read_error_keeps_evidence_missing_on_local_launch() {
        let (_dir, db) = crate::test_support::open_db();
        let (arms, outcomes) = for_launch(&db, "exec_missing", &ExperimentArmSet::new(), false).unwrap();
        assert_eq!(arms, None);
        assert!(outcomes.is_empty());
    }

    #[test]
    fn unconfigured_remote_retains_assignment_without_claiming_application() {
        use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
        let (_dir, db) = open_db();
        let task = create_test_chore(&db, create_product(&db), "Remote evidence");
        let execution = create_ready_chore_execution(&db, &task.id);
        assert_eq!(
            for_launch(&db, &execution.id, &ExperimentArmSet::new(), true)
                .unwrap()
                .0,
            None
        );
        let arms = r#"{"terse_worker_output_instructions":"treatment"}"#;
        db.record_execution_launch(&crate::work::ExecutionLaunchRecord {
            execution_id: &execution.id,
            driver: "claude",
            model: "opus",
            effort_level: None,
            experiment_arms: Some(arms),
        })
        .unwrap();
        let (recorded, mut applications) = for_launch(&db, &execution.id, &ExperimentArmSet::new(), true).unwrap();
        assert_eq!(recorded.as_deref(), Some(arms));
        decision(
            &mut applications,
            crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            false,
            None,
            "worker_kind",
        );
        assert_eq!(
            applications[crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT],
            TreatmentApplication::not_applied("launch_experiments_unconfigured")
        );
        assert_eq!(
            db.stored_experiment_arms(&execution.id).unwrap(),
            crate::work::StoredExperimentArms::Recorded(arms.into())
        );
    }

    #[test]
    fn remote_options_do_not_claim_local_treatments() {
        let mut arms = ExperimentArmSet::new();
        arms.insert(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm::Treatment);
        arms.insert(BLOCKING_WAITS_EXPERIMENT, ExperimentArm::Treatment);
        arms.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
        arms.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
        let mut outcomes = initial(&arms);
        remote_launch_options(&mut outcomes);
        assert_eq!(
            outcomes[CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT],
            TreatmentApplication::not_applied("remote_launch_options_unsupported")
        );
        assert_eq!(
            outcomes[BLOCKING_WAITS_EXPERIMENT],
            TreatmentApplication::not_applied("remote_launch_options_unsupported")
        );
        assert_eq!(
            outcomes[RANGED_READS_EXPERIMENT],
            TreatmentApplication::not_applied("remote_launch_options_unsupported")
        );
        assert_eq!(
            outcomes[CI_WATCH_GUARD_EXPERIMENT],
            TreatmentApplication::not_applied("remote_launch_options_unsupported")
        );
        decision(&mut outcomes, BLOCKING_WAITS_EXPERIMENT, true, Some("prompt"), "");
        remote_launch_options(&mut outcomes);
        assert_eq!(
            outcomes[BLOCKING_WAITS_EXPERIMENT],
            TreatmentApplication::applied(Some("prompt"))
        );
    }

    #[test]
    fn assignment_exclusions_survive_later_gates() {
        for (arm, reason) in [
            (ExperimentArm::Control, "control"),
            (ExperimentArm::Stopped, "stopped"),
            (ExperimentArm::NotApplicable, "driver_not_applicable"),
            (ExperimentArm::NotEligible, "not_eligible"),
        ] {
            let mut arms = ExperimentArmSet::new();
            arms.insert(BLOCKING_WAITS_EXPERIMENT, arm);
            let mut outcomes = initial(&arms);
            decision(&mut outcomes, BLOCKING_WAITS_EXPERIMENT, true, Some("prompt"), "");
            assert_eq!(
                outcomes[BLOCKING_WAITS_EXPERIMENT],
                TreatmentApplication::not_applied(reason)
            );
        }
    }

    #[test]
    fn a_family_treated_without_a_split_reaches_the_gates_like_a_treatment_family() {
        for arm in [ExperimentArm::Treatment, ExperimentArm::Unsplit] {
            let mut arms = ExperimentArmSet::new();
            arms.insert(BLOCKING_WAITS_EXPERIMENT, arm);
            let mut outcomes = initial(&arms);
            assert_eq!(
                outcomes[BLOCKING_WAITS_EXPERIMENT],
                TreatmentApplication::not_applied("no_launch_treatment")
            );
            decision(&mut outcomes, BLOCKING_WAITS_EXPERIMENT, true, Some("prompt"), "");
            assert_eq!(
                outcomes[BLOCKING_WAITS_EXPERIMENT],
                TreatmentApplication::applied(Some("prompt"))
            );
        }
    }
}
