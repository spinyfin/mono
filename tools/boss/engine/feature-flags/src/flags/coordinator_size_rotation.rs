use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    QualificationSource,
};

pub const COORDINATOR_SIZE_ROTATION_EXPERIMENT: &str = "coordinator_size_rotation";
pub const RANK: u32 = 456;
pub const EXPERIMENT_PRIORITY: u32 = 150;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_SIZE_ROTATION_EXPERIMENT,
    description: "Experiment `coordinator_size_rotation` (token-consumption investigation R8 step 2; lane `coordinator_context`, all-or-nothing with no split flag). When a terminal coordinator session launched under this experiment passes 150k observed main-session context tokens, the engine rotates it to a fresh session through the existing handoff flow (bounded by a minimum interval between rotations). Takes effect at the next coordinator session (a manual coordinator reset applies it at once). Held back while `coordinator_autocompact` is also on. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false to stop automatic rotations immediately.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment coordinator sessions are handed off to a fresh session after passing 150k context tokens; control sessions are not rotated.",
    key: COORDINATOR_SIZE_ROTATION_EXPERIMENT,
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
