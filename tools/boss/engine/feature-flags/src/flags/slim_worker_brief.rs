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
