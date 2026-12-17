use crate::{ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec};
use crate::{GuardrailSample, QualificationSource};

/// Key of the experiment that routes a treated family's Claude design and
/// investigation runs one step down: `large` effort at `high`, and `small` or
/// `medium` effort on the investigation model instead of the design model.
pub const INVESTIGATION_ROUTING_EXPERIMENT: &str = "investigation_routing";

/// Splits [`INVESTIGATION_ROUTING_EXPERIMENT`] between half of families and all.
pub const INVESTIGATION_ROUTING_AB_SPLIT_FLAG: &str = "investigation_routing_ab_split";

pub const RANK: u32 = 440;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: INVESTIGATION_ROUTING_EXPERIMENT,
    description: "Experiment `investigation_routing` (token-consumption investigation R9; no lane). For a treated PR family on the Claude driver, a design or investigation run at `large` effort launches at Claude `high` instead of `xhigh`, and a design run without investigation reasoning at `small` or `medium` effort launches on Opus instead of Fable. Investigation reasoning at `trivial`, `small` and `medium` uses Opus unconditionally in every arm. An explicit design `xhigh` setting, a model pin and every other effort level are unchanged, and first-round Deep reviewers stay on Opus. Which families are treated is decided by `investigation_routing_ab_split`, and every launch records its family's arm so the arms can be compared in the Token Usage window by effort and model. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next launch gets today's routing; a worker already running keeps the model and effort it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    450,
    FeatureFlagSpec {
        name: INVESTIGATION_ROUTING_AB_SPLIT_FLAG,
        description: "Run `investigation_routing` as an A/B experiment on half of PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides share one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has no effect while `investigation_routing` is off. DEFAULT ON, so switching `investigation_routing` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 80;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment Claude design and investigation runs are routed to lower effort or a cheaper model in some tiers; control runs keep today's routing.",
    key: INVESTIGATION_ROUTING_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::InvestigationRouting,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    },
};
