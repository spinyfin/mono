use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the experiment that gives a treated family's CI-fix revision a
/// detailed failure brief (failing jobs, Bazel targets and capped error excerpts) instead of today's short "Fix failing CI: …" context.
pub const CI_FIX_DETAILED_BRIEF_EXPERIMENT: &str = "ci_fix_detailed_brief";

/// Splits [`CI_FIX_DETAILED_BRIEF_EXPERIMENT`] between half of families and all.
pub const CI_FIX_DETAILED_BRIEF_AB_SPLIT_FLAG: &str = "ci_fix_detailed_brief_ab_split";

pub const RANK: u32 = 435;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_FIX_DETAILED_BRIEF_EXPERIMENT,
    description: "Experiment `ci_fix_detailed_brief` (token-consumption investigation; worker_prompt lane). A CI-fix revision for a treated PR family launches with a detailed failure brief built at mint from Buildkite and GitHub (failing jobs with build number, URL, host/agent, OS and start/finish timestamps; Bazel target labels and FAIL/TIMEOUT/build-error/flaky status; a capped decisive-error excerpt and infrastructure classification) plus guardrails against raising budgets, timeouts, retries, skips or cache bypasses. Control keeps today's short CI-fix brief. Gathering is bounded to 45 seconds and stored once before revision creation. If gathering detail fails, the brief explicitly reports the reason and retains available per-job evidence; the revision still mints. Includes queue-CI revisions. Workers reproduce only the named failing targets, never full local Bazel or Clippy sweeps. Which families are treated is decided by `ci_fix_detailed_brief_ab_split`, and every launch records its family's arm so the arms can be compared in the Token Usage window. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next launch (including a retry) gets today's brief; a worker already running keeps the brief it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    436,
    FeatureFlagSpec {
        name: CI_FIX_DETAILED_BRIEF_AB_SPLIT_FLAG,
        description: "Run `ci_fix_detailed_brief` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `ci_fix_detailed_brief` is off. DEFAULT ON, so switching `ci_fix_detailed_brief` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 150;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment CI-fix revisions start with a detailed Buildkite and GitHub failure brief; control revisions get today's short brief.",
    key: CI_FIX_DETAILED_BRIEF_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "ci_fix_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn ci_fix_detailed_brief_holds_worker_prompt_lane_and_splits() {
        let spec = EXPERIMENTS
            .iter()
            .find(|spec| spec.key == CI_FIX_DETAILED_BRIEF_EXPERIMENT)
            .expect("ci_fix_detailed_brief is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        let (_tmp, store) = store();
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 0));
        store.set(CI_FIX_DETAILED_BRIEF_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            ExperimentState::Split
        );
        assert!(store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 49));
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 50));
        store.set(BLOCKING_WAITS_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CI_FIX_DETAILED_BRIEF_EXPERIMENT),
            ExperimentState::Held {
                holder: BLOCKING_WAITS_EXPERIMENT
            }
        );
        store.set(CI_FIX_DETAILED_BRIEF_EXPERIMENT, false).unwrap();
        assert!(!store.is_experiment_treated(CI_FIX_DETAILED_BRIEF_EXPERIMENT, 0));
    }
}
