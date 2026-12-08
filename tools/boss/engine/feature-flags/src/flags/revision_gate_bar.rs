use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the revision severity bar experiment: a finding in one of the four
/// always-on categories (regression, duplication, deferred scope, agent-isms)
/// mints a revision only at medium severity or above.
pub const REVISION_GATE_BAR_EXPERIMENT: &str = "revision_gate_bar";

/// Splits [`REVISION_GATE_BAR_EXPERIMENT`] between half of families and all.
pub const REVISION_GATE_BAR_AB_SPLIT_FLAG: &str = "revision_gate_bar_ab_split";

pub const RANK: u32 = 470;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVISION_GATE_BAR_EXPERIMENT,
    description: "Experiment `revision_gate_bar` (token-consumption investigation R2 step 3; lane \
             `pre_merge_review`). For treated PR families, a pre-merge review finding in one of the four \
             always-on categories (regression, duplication, deferred scope, agent-isms) mints a revision only \
             at medium severity or above. Critical and high findings always mint one. Findings below the bar \
             are posted in one PR comment rather than dropped. Which PR families are treated is decided by \
             `revision_gate_bar_ab_split`, and every launch records its family's arm in the execution's launch \
             record. Has no effect while `token_experiments` is off, and is held back while an earlier-registered \
             experiment in the `pre_merge_review` lane is splitting. DEFAULT OFF: ships inert. Kill switch: set false and \
             the next verdict uses today's gate.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    480,
    FeatureFlagSpec {
        name: REVISION_GATE_BAR_AB_SPLIT_FLAG,
        description: "Run `revision_gate_bar` as an A/B experiment on half of PR families, chosen by a stable hash \
             of the PR family and the experiment key. A work item and all of its revisions, reviews and guides \
             share one arm. On: half of families are treated and the rest are control. Off: every family is \
             treated. Has no effect while `revision_gate_bar` is off. DEFAULT ON, so switching \
             `revision_gate_bar` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 100;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: REVISION_GATE_BAR_EXPERIMENT,
    lane: Some(ExperimentLane::PreMergeReview),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "review_finding_revision",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
