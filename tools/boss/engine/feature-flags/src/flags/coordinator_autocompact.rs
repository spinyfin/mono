use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    QualificationSource,
};

pub const COORDINATOR_AUTOCOMPACT_EXPERIMENT: &str = "coordinator_autocompact";
pub const RANK: u32 = 455;
pub const EXPERIMENT_PRIORITY: u32 = 140;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_AUTOCOMPACT_EXPERIMENT,
    description: "Experiment `coordinator_autocompact` (token-consumption investigation R8 step 1; lane `coordinator_context`, all-or-nothing with no split flag). Launches the terminal coordinator session with `--autocompact 150k` so Claude compacts earlier instead of carrying >150k context across turns. Takes effect at the next coordinator session (a manual coordinator reset applies it at once). Mutually exclusive with `coordinator_size_rotation`: when both are on, `coordinator_autocompact` holds the lane. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and reset the coordinator to return to the default window.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment coordinator sessions auto-compact at 150k context tokens; control sessions keep the default compaction window.",
    key: COORDINATOR_AUTOCOMPACT_EXPERIMENT,
    lane: Some(ExperimentLane::CoordinatorContext),
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        primary_stage: "coordinator_session",
        applicable_drivers: ApplicableDrivers::All,
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        run_predicate: None,
    },
};
