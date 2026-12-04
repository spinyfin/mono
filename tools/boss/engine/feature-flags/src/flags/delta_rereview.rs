use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the delta re-review experiment: from the second pre-merge review
/// round on, run one Light-tier reviewer with no supervisor and a delta brief.
pub const DELTA_REREVIEW_EXPERIMENT: &str = "delta_rereview";

/// Splits [`DELTA_REREVIEW_EXPERIMENT`] between half of families and all.
pub const DELTA_REREVIEW_AB_SPLIT_FLAG: &str = "delta_rereview_ab_split";

pub const RANK: u32 = 340;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DELTA_REREVIEW_EXPERIMENT,
    description: "Experiment `delta_rereview` (token-consumption investigation R2 step 1; lane \
             `pre_merge_review`, requires `review_batch_fanout`). For treated PR families, pre-merge review \
             rounds after the first use one Light-tier reviewer with no consolidating supervisor and a delta \
             brief carrying the prior round's findings, the diff since the last reviewed commit, the PR \
             changed-file list, and one explicit whole-PR duplication check over that list. First-round reviews \
             always run the full multi-agent batch. Which PR families are treated is decided by \
             `delta_rereview_ab_split`, and every launch records its family's arm in the execution's launch \
             record. Has no effect while `token_experiments` or `review_batch_fanout` is off, and is held back \
             while another experiment in the `pre_merge_review` lane is also on. DEFAULT OFF: ships inert. \
             Kill switch: set false and the next repeat-review admission uses the full fan-out batch.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    350,
    FeatureFlagSpec {
        name: DELTA_REREVIEW_AB_SPLIT_FLAG,
        description: "Run `delta_rereview` as an A/B experiment on half of PR families, chosen by a stable hash of \
             the PR family and the experiment key. A work item and all of its revisions, reviews and guides share \
             one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has \
             no effect while `delta_rereview` or `review_batch_fanout` is off. DEFAULT ON, so switching \
             `delta_rereview` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 40;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: DELTA_REREVIEW_EXPERIMENT,
    lane: Some(ExperimentLane::PreMergeReview),
    requires: &["review_batch_fanout"],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::MergedFamilies),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "pre_merge_review",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
