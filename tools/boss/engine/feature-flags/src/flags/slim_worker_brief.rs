use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Key of the slim-worker-brief experiment: state each worker rule once (long
/// form in the worker rules, one-line pointer in the brief) and gate
/// kind-specific sections to the execution kinds that can use them.
pub const SLIM_WORKER_BRIEF_EXPERIMENT: &str = "slim_worker_brief";

/// Splits [`SLIM_WORKER_BRIEF_EXPERIMENT`] between half of families and all.
pub const SLIM_WORKER_BRIEF_AB_SPLIT_FLAG: &str = "slim_worker_brief_ab_split";

pub const RANK: u32 = 550;
pub const EXPERIMENT_PRIORITY: u32 = 170;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SLIM_WORKER_BRIEF_EXPERIMENT,
    description: "Experiment `slim_worker_brief` (token-consumption investigation R3 steps 2–3; lane \
                 `worker_prompt`). Treated Standard workers on every driver get each rule stated once (long form in the \
                 worker rules, one-line pointer in the brief), with kind-specific sections such as the file-count \
                 protocol and done-declaration options gated to the execution kinds that can use them. Which PR families \
                 are treated is decided by `slim_worker_brief_ab_split`, and every launch records its family's arm in \
                 the launch record. Has no effect while `token_experiments` is off, and is held back while another \
                 earlier-registered experiment in the `worker_prompt` lane is splitting. DEFAULT OFF: ships inert. Kill switch: \
                 set false and the next launch gets today's rules and brief; a worker already running keeps what it \
                 started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    560,
    FeatureFlagSpec {
        name: SLIM_WORKER_BRIEF_AB_SPLIT_FLAG,
        description: "Run `slim_worker_brief` as an A/B experiment on half of PR families, chosen by a stable hash \
                 of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share \
                 one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has \
                 no effect while `slim_worker_brief` is off. DEFAULT ON, so switching `slim_worker_brief` on starts the \
                 split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: SLIM_WORKER_BRIEF_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn slim_worker_brief_is_registered_in_the_prompt_lane_and_ships_inert() {
        let position = |key: &str| EXPERIMENTS.iter().position(|spec| spec.key == key).unwrap();
        assert!(position(BLOCKING_WAITS_EXPERIMENT) < position(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT));
        assert!(position(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT) < position(SLIM_WORKER_BRIEF_EXPERIMENT));
        assert!(position(CI_FIX_DETAILED_BRIEF_EXPERIMENT) < position(SLIM_WORKER_BRIEF_EXPERIMENT));
        assert!(position(crate::flags::ci_as_checkleft::KEY) < position(SLIM_WORKER_BRIEF_EXPERIMENT));
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == SLIM_WORKER_BRIEF_EXPERIMENT)
            .expect("slim_worker_brief must be registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), SLIM_WORKER_BRIEF_AB_SPLIT_FLAG);

        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(SLIM_WORKER_BRIEF_EXPERIMENT),
            ExperimentState::Off
        );
        assert!(store.resolve_experiment_arms(|_| 0).is_empty());

        store.set(SLIM_WORKER_BRIEF_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(SLIM_WORKER_BRIEF_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 10).get(SLIM_WORKER_BRIEF_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(SLIM_WORKER_BRIEF_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Sharing the worker_prompt lane: blocking_waits is registered first and holds the lane.
        store.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(SLIM_WORKER_BRIEF_EXPERIMENT),
            ExperimentState::Held {
                holder: BLOCKING_WAITS_EXPERIMENT,
            }
        );
        let both = store.resolve_experiment_arms(|_| 10);
        assert_eq!(both.get(BLOCKING_WAITS_EXPERIMENT), Some(ExperimentArm::Treatment));
        assert_eq!(both.get(SLIM_WORKER_BRIEF_EXPERIMENT), None);
        store.set(BLOCKING_WAITS_EXPERIMENT, false).unwrap();

        // terse_worker_output_instructions is registered before slim_worker_brief and holds its lane.
        store.set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(SLIM_WORKER_BRIEF_EXPERIMENT),
            ExperimentState::Held {
                holder: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            }
        );
        store.set(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, false).unwrap();

        store.set(SLIM_WORKER_BRIEF_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(SLIM_WORKER_BRIEF_EXPERIMENT),
            ExperimentState::All
        );
        assert!(
            store
                .resolve_experiment_arms(|_| 90)
                .is_treated(SLIM_WORKER_BRIEF_EXPERIMENT)
        );
    }
}
