use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Stable key for the review-finding revision pinned evidence experiment.
pub const REVIEW_FIX_EVIDENCE_V1_EXPERIMENT: &str = "review_fix_evidence_v1";

/// Companion flag splitting [`REVIEW_FIX_EVIDENCE_V1_EXPERIMENT`] between half
/// of PR families and all families.
pub const REVIEW_FIX_EVIDENCE_V1_AB_SPLIT_FLAG: &str = "review_fix_evidence_v1_ab_split";

pub const RANK: u32 = 495;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
    description: "Experiment `review_fix_evidence_v1` (lane `worker_prompt`, held while an earlier `worker_prompt` experiment is splitting). A pre-merge review-finding revision for a treated PR family starts with a compact evidence section pinned to the reviewed commit SHA: a 1-line-per-finding anchor index (without duplicating full finding prose), affected diff hunks with repository-relative paths and line anchors from existing artifacts, recorded test/CI outcomes at the reviewed commit, and an explicit stale-head warning whenever HEAD or local workspace history moved. Missing or untrusted evidence is reported explicitly or falls back to today's revision prompt. Full findings, disposition rules, original evidence, and repository access remain unchanged. Control and non-review-finding revisions are unchanged. Requires `token_experiments`. DEFAULT OFF: ships inert. Kill switch: set false and the next launch (including a retry) gets today's prompt.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    496,
    FeatureFlagSpec {
        name: REVIEW_FIX_EVIDENCE_V1_AB_SPLIT_FLAG,
        description: "Run `review_fix_evidence_v1` as an A/B split across half of PR families using a stable family/key hash. On: half of families are treated and half are control. Off: every family is treated while `review_fix_evidence_v1` is on. Has no effect while `review_fix_evidence_v1` is off. DEFAULT ON.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

/// Behind `blocking_waits` (120), `ci_fix_detailed_brief` (150), `ci_as_checkleft` (160),
/// and `containing_project_slim_v2` (180) in `ExperimentLane::WorkerPrompt`.
pub const EXPERIMENT_PRIORITY: u32 = 190;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment review-finding revisions start with compact findings anchors, affected diff hunks, and recorded test outcomes pinned to the reviewed commit; control revisions get today's prompt.",
    key: REVIEW_FIX_EVIDENCE_V1_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_finding_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn review_fix_evidence_v1_ships_inert_splits_and_obeys_worker_prompt_lane() {
        let key = REVIEW_FIX_EVIDENCE_V1_EXPERIMENT;
        let split_flag = REVIEW_FIX_EVIDENCE_V1_AB_SPLIT_FLAG;
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .expect("review_fix_evidence_v1 is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), split_flag);
        assert_eq!(spec.focus.primary_stage, "review_finding_revision");
        assert_eq!(
            spec.focus.primary_metric(),
            ExperimentPrimaryMetric::TokensPerFinishedFamily
        );
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::All);
        assert_eq!(spec.focus.run_predicate, None);

        let (_tmp, flags) = store();
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert!(!flags.is_experiment_treated(key, 0));
        assert!(flags.resolve_experiment_arms(|_| 0).is_empty());

        flags.set(key, true).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::Split);
        assert!(flags.is_experiment_treated(key, 49));
        assert!(!flags.is_experiment_treated(key, 50));

        for holder in [
            BLOCKING_WAITS_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
            crate::flags::ci_as_checkleft::KEY,
            CONTAINING_PROJECT_SLIM_EXPERIMENT,
        ] {
            flags.set(holder, true).unwrap();
            assert_eq!(flags.experiment_state(key), ExperimentState::Held { holder });
            assert_eq!(flags.resolve_experiment_arms(|_| 0).get(key), None);
            flags.set(holder, false).unwrap();
        }

        flags.set(split_flag, false).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::All);
        assert!(flags.is_experiment_treated(key, 99));

        flags.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(flags.experiment_state(key), ExperimentState::Off);
        assert!(!flags.is_experiment_treated(key, 0));
    }
}
