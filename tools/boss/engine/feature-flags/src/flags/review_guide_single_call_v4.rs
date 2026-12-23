use crate::QualificationSource;
use crate::flags::UTILITY_CALL_USAGE_RECORDING_FLAG;
use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
};

/// Key of the experiment that writes a treated family's review guide with one
/// direct utility-model call fed by the captured source packet, instead of an
/// agent session. No lane; it composes with the adopted once-per-PR guide.
pub const REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT: &str = "review_guide_single_call_v4";

/// Splits [`REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT`] between half of families and all.
pub const REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG: &str = "review_guide_single_call_v4_ab_split";

pub const RANK: u32 = 391;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
    description: "Experiment `review_guide_single_call_v4`, restarted because the treatment call moved from Sonnet 4.6 to the Sonnet family model (currently `claude-sonnet-5-6`, explicit `medium` effort) (token-consumption investigation R6, longer-term step; no lane). For a treated PR family the review guide is written by one direct utility-model call fed by the captured source packet, instead of an agent session, and the reply goes through the same guide validation. The call cannot explore the repository, so it links only to lines the prompt shows it. A call that fails or returns an invalid guide fails the attempt exactly as an agent run would, and Retry runs it again. Which families are treated is decided by `review_guide_single_call_v4_ab_split`. Has no effect while `token_experiments` is off. Token use of the call is recorded in the utility-call ledger and counts in `boss cost` and the Token Usage window; the experiment runs only while `utility_call_usage_recording` is on. DEFAULT OFF: ships inert. Kill switch: set false and the next guide launch uses an agent session; a call already in flight finishes.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    392,
    FeatureFlagSpec {
        name: REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG,
        description: "Run `review_guide_single_call_v4` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `review_guide_single_call_v4` is off. DEFAULT ON, so switching `review_guide_single_call_v4` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 35;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment review guides are written by one direct utility-model call; control guides are written by an agent session.",
    key: REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT,
    lane: None,
    requires: &[UTILITY_CALL_USAGE_RECORDING_FLAG],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_guide",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn review_guide_single_call_has_no_lane_and_splits() {
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT)
            .expect("review_guide_single_call_v4 is registered");
        assert_eq!(spec.lane, None);
        assert_eq!(spec.requires, [crate::UTILITY_CALL_USAGE_RECORDING_FLAG]);
        assert!(spec.splits);
        assert_eq!(spec.focus.primary_stage, "review_guide");
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::All);
        assert_eq!(spec.focus.run_predicate, None);
        assert_eq!(ab_split_flag_name(spec.key), REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG);
    }

    #[test]
    fn review_guide_single_call_honours_split_and_stop_independently() {
        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT),
            ExperimentState::Off
        );
        assert!(!store.is_enabled(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT));
        assert!(store.is_enabled(REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG));
        store.set(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store.experiment_state(REVIEW_GUIDE_WHEN_READY_EXPERIMENT),
            ExperimentState::Off,
            "the adopted once-per-PR guide is independent of this experiment"
        );
        assert!(
            store
                .resolve_experiment_arms(|_| 10)
                .is_treated(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT)
        );
        assert!(
            !store
                .resolve_experiment_arms(|_| 90)
                .is_treated(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT)
        );

        store.set(REVIEW_GUIDE_SINGLE_CALL_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT),
            ExperimentState::All
        );

        store.set(crate::UTILITY_CALL_USAGE_RECORDING_FLAG, false).unwrap();
        assert!(
            store.resolve_experiment_arms(|_| 10).is_empty(),
            "no family is enrolled while the call's token use would go unrecorded"
        );
        store.set(crate::UTILITY_CALL_USAGE_RECORDING_FLAG, true).unwrap();

        store.set(REVIEW_GUIDE_SINGLE_CALL_EXPERIMENT, false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());
    }
}
