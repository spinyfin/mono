use crate::{
    ApplicableDrivers, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
    QualificationSource,
};

pub const RANK: u32 = 320;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "containing_project_slim",
    description: "Slim project context in worker briefs and review guides: retain declared dependencies and summarize other items. Ships inert. Held behind blocking_waits, terse_worker_output_instructions, ci_as_build, ci_fix_detailed_brief, ci_as_checkleft and slim_worker_brief in worker_prompt; switching off restores subsequent launches.",
    category: "experiments",
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT_PRIORITY: u32 = 180;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: "containing_project_slim",
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        primary_stage: "review_guide",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
    },
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    330,
    FeatureFlagSpec {
        name: "containing_project_slim_ab_split",
        description: "Split containing_project_slim across half of PR families. Off treats every family while the experiment is enabled.",
        category: "experiments",
        default_enabled: true,
        capability_id: None,
    },
)];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExperimentArm, ExperimentState, FeatureFlagsStore};

    #[test]
    fn inert_split_stop_and_worker_prompt_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        store.load().unwrap();
        let key = SPEC.name;
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
        store.set(key, true).unwrap();
        assert_eq!(
            store.resolve_experiment_arms(|_| 0).get(key),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 99).get(key),
            Some(ExperimentArm::Control)
        );
        for holder in [
            "blocking_waits",
            "terse_worker_output_instructions",
            "ci_as_build",
            "ci_fix_detailed_brief",
            "ci_as_checkleft",
            "slim_worker_brief",
        ] {
            store.set(holder, true).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::Held { holder });
            assert_eq!(store.resolve_experiment_arms(|_| 0).get(key), None);
            store.set(holder, false).unwrap();
        }
        store.set("containing_project_slim_ab_split", false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 99).is_treated(key));
        store.set("token_experiments", false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
    }
}
