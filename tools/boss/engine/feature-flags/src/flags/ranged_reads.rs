use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, GuardrailSample,
    QualificationSource,
};

/// Key of the ranged-reads experiment: refuse a whole-file `Read` of a file
/// over 350 lines for treated Claude Standard workers, and lower the read
/// output cap. No lane; it may overlap any other experiment.
pub const RANGED_READS_EXPERIMENT: &str = "ranged_reads";

/// Splits [`RANGED_READS_EXPERIMENT`] between half of families and all.
pub const RANGED_READS_AB_SPLIT_FLAG: &str = "ranged_reads_ab_split";

pub const RANK: u32 = 570;
pub const EXPERIMENT_PRIORITY: u32 = 180;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RANGED_READS_EXPERIMENT,
    description: "Experiment `ranged_reads` (token-consumption investigation R7 step 1; no lane). Treated Claude \
                 Standard workers have a `Read` of a file over 350 lines refused unless it carries both an `offset` and \
                 a `limit`; the refusal says to locate the lines with a line-numbered search (`rg -n`) first. Treated \
                 launches also lower the per-read output cap (`CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS`, default \
                 25,000) as a backstop. Reviewers are never treated. Control launches are unchanged. Which PR families \
                 are treated is decided by `ranged_reads_ab_split`. Has no effect while `token_experiments` is off. \
                 DEFAULT OFF: ships inert. Kill switch: set false and the next launch carries no guard; a worker \
                 already running keeps the one it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    580,
    FeatureFlagSpec {
        name: RANGED_READS_AB_SPLIT_FLAG,
        description: "Run `ranged_reads` as an A/B experiment on half of PR families, chosen by a stable hash of \
                 the PR family and the experiment key. A work item and all of its revisions, reviews and guides share \
                 one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has \
                 no effect while `ranged_reads` is off. DEFAULT ON, so switching `ranged_reads` on starts the split; \
                 turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment Claude workers must give an offset and limit to read files over 350 lines; control workers read files without that restriction.",
    key: RANGED_READS_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    },
};
