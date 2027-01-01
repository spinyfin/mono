use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for this post-merge experiment.
pub const POST_MERGE_FOLLOWUP_BAR_EXPERIMENT: &str = "post_merge_followup_bar_v2";
/// Split this experiment between half of families and all families.
pub const POST_MERGE_FOLLOWUP_BAR_AB_SPLIT_FLAG: &str = "post_merge_followup_bar_v2_ab_split";

pub const RANK: u32 = 460;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: POST_MERGE_FOLLOWUP_BAR_EXPERIMENT,
    description: "Experiment `post_merge_followup_bar_v2` (successor to retired `post_merge_followup_bar`, restarted when Bedrock joined the population). A treated family's post-merge verdict mints follow-up work only for critical or high findings. Lower findings remain recorded on the verdict and are excluded from follow-up instructions and scope decisions. Pre-merge verdicts are unchanged. Requires token_experiments. Shares the post_merge_review lane; an earlier splitting experiment holds this one. DEFAULT OFF: ships inert. Kill switch: turn off to restore the control policy at the next trigger or verdict apply.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    461,
    FeatureFlagSpec {
        name: POST_MERGE_FOLLOWUP_BAR_AB_SPLIT_FLAG,
        description: "On: treat half of PR families using a stable family/key hash. Off: treat every family. Has no effect while post_merge_followup_bar_v2 is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT_PRIORITY: u32 = 90;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment post-merge reviews create follow-up work only for critical or high findings; control reviews keep the usual follow-up bar.",
    key: POST_MERGE_FOLLOWUP_BAR_EXPERIMENT,
    lane: Some(ExperimentLane::PostMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "post_merge_follow_up",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExperimentArm, ExperimentState, FeatureFlagsStore};

    #[test]
    fn post_merge_followup_bar_ships_inert_splits_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let flags = FeatureFlagsStore::new(dir.path().join("flags.toml"));
        flags.load().unwrap();
        let key = POST_MERGE_FOLLOWUP_BAR_EXPERIMENT;
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert_eq!(flags.resolve_experiment_arms(|_| 0).get(key), None);
        flags.set(key, true).unwrap();
        assert_eq!(
            flags.resolve_experiment_arms(|_| 0).get(key),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            flags.resolve_experiment_arms(|_| 99).get(key),
            Some(ExperimentArm::Control)
        );
        flags.set(&crate::ab_split_flag_name(key), false).unwrap();
        assert!(flags.resolve_experiment_arms(|_| 99).is_treated(key));
        flags.set("token_experiments", false).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        flags.set("token_experiments", true).unwrap();
        flags.set(key, false).unwrap();
        flags.set(&crate::ab_split_flag_name(key), true).unwrap();
    }

    #[test]
    fn post_merge_lane_holder_blocks_followup_bar_only_while_splitting() {
        let holder = ExperimentSpec {
            key: "post_merge_lane_fixture",
            ..EXPERIMENT
        };
        let specs = [holder, EXPERIMENT];
        for splitting in [true, false] {
            let flag = |name: &str| name != "post_merge_lane_fixture_ab_split" || splitting;
            assert_eq!(
                crate::experiment_state(&specs, POST_MERGE_FOLLOWUP_BAR_EXPERIMENT, &flag),
                if splitting {
                    ExperimentState::Held { holder: holder.key }
                } else {
                    ExperimentState::Split
                }
            );
            assert_eq!(
                crate::resolve_arms(&specs, &flag, &|_| 0).get(POST_MERGE_FOLLOWUP_BAR_EXPERIMENT),
                if splitting {
                    None
                } else {
                    Some(ExperimentArm::Treatment)
                }
            );
        }
    }
}
