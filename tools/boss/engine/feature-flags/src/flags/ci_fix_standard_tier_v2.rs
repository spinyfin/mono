use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentRunPredicate, ExperimentSpec,
    FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Historical key of the first CI-fix standard-tier experiment, which targeted
/// no-evidence CI-fix revisions minted at Investigation reasoning. Retired on
/// 2026-12-08 in favour of [`CI_FIX_STANDARD_TIER_V2_EXPERIMENT`]: no flags
/// remain, and recorded arms still read through
/// `boss cost experiment ci_fix_standard_tier`.
pub const CI_FIX_STANDARD_TIER_EXPERIMENT: &str = "ci_fix_standard_tier";

/// Key of the v2 CI-fix effort step-down experiment: lowers effort by one
/// level (floored at `small`) for Standard-reasoning, evidence-bearing CI-fix
/// revisions while keeping the same model tier and reasoning.
pub const CI_FIX_STANDARD_TIER_V2_EXPERIMENT: &str = "ci_fix_standard_tier_v2";

/// Splits [`CI_FIX_STANDARD_TIER_V2_EXPERIMENT`] between half of families and all.
pub const CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG: &str = "ci_fix_standard_tier_v2_ab_split";

pub const RANK: u32 = 420;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
    description: "Experiment `ci_fix_standard_tier_v2` (successor to retired `ci_fix_standard_tier`; no lane). An engine-minted CI-fix revision carrying failing-check evidence (minted at standard reasoning) launches one effort level lower than control would, floored at `small`, on the same model tier and reasoning. Investigation-reasoning CI-fix revisions, non-CI-fix revisions, and `ci_remediation` retriggers are untouched. Which families are treated is decided by `ci_fix_standard_tier_v2_ab_split`, and every launch records its family's arm and predicate match so the arms can be compared in the Token Usage window. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next launch (including a retry) gets control effort; a worker already running keeps the effort it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    430,
    FeatureFlagSpec {
        name: CI_FIX_STANDARD_TIER_V2_AB_SPLIT_FLAG,
        description: "Run `ci_fix_standard_tier_v2` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `ci_fix_standard_tier_v2` is off. DEFAULT ON, so switching `ci_fix_standard_tier_v2` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 70;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment engine-minted CI-fix revisions launch one effort level lower (not below small); control revisions keep their normal effort.",
    key: CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::ExperimentMatches,
        primary_stage: "ci_fix_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: Some(ExperimentRunPredicate::CiFixStandardReasoning),
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn ci_fix_standard_tier_v2_declares_standard_reasoning_run_predicate_and_retires_v1() {
        assert_eq!(experiment_run_predicate(CI_FIX_STANDARD_TIER_EXPERIMENT), None);
        assert!(is_retired_experiment(CI_FIX_STANDARD_TIER_EXPERIMENT));
        let retired = retired_experiment(CI_FIX_STANDARD_TIER_EXPERIMENT).expect("retired v1");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Restarted);
        assert_eq!(retired.successor, Some(CI_FIX_STANDARD_TIER_V2_EXPERIMENT));
        assert_eq!(retired.on, "2026-12-08");
        assert!(
            REGISTRY.iter().all(
                |flag| flag.name != CI_FIX_STANDARD_TIER_EXPERIMENT && flag.name != "ci_fix_standard_tier_ab_split"
            ),
            "retired v1 flags must be absent from REGISTRY"
        );

        assert_eq!(
            experiment_run_predicate(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            Some(ExperimentRunPredicate::CiFixStandardReasoning)
        );
        assert_eq!(
            ExperimentRunPredicate::CiFixStandardReasoning.label(),
            "Standard CI-fix revision with failing-check evidence"
        );
        let spec = ExperimentKey::CI_FIX_STANDARD_TIER_V2.spec();
        assert_eq!(spec.focus.primary_stage, "ci_fix_revision");
        assert_eq!(spec.focus.qualification_source, QualificationSource::ExperimentMatches);
        assert_eq!(spec.focus.guardrail, Some(GuardrailSample::Families));
        assert!(spec.splits);
        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(CI_FIX_STANDARD_TIER_V2_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(experiment_run_predicate(DELTA_REREVIEW_EXPERIMENT), None);
        assert_eq!(experiment_run_predicate("unregistered_key"), None);
    }
}
