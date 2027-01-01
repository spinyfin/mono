//! Final-program registry. Join every owning crate's declaration exactly once.

use std::sync::LazyLock;

use boss_feature_flags::{
    ExperimentSpec, FeatureFlagSpec, FlagDeclaration, FlagKind, RetiredExperiment, RouteTrialSpec,
};

boss_feature_flags::declare_flags! {
    pub const HUMAN_TASK_PLACEMENT: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "human_task_placement",
        category: "coordinator",
        description: "Place unfinished, unparked human-driven root tasks with no unfinished dependency in Review > Needs Attention and refuse dragging them to Doing or Backlog. Default on; turn off to restore previous placement and drag behaviour.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2026, 12, 31),
    };
}

pub const ENGINE_DECLARATIONS: &[FlagDeclaration] = &[
    FLAG_DECLARATION,
    boss_experiments::FLAG_DECLARATION,
    boss_work_db::human_setup::FLAG_DECLARATION,
];

/// Legacy ordering is preserved; new declarations follow in joined-slice order.
pub static ENGINE_FLAGS: LazyLock<Vec<FeatureFlagSpec>> = LazyLock::new(|| {
    let mut flags = boss_feature_flags::REGISTRY.clone();
    for entry in ENGINE_DECLARATIONS.iter().flat_map(|declaration| declaration.entries) {
        flags.push(entry.spec.clone());
        flags.extend(entry.companion.clone());
    }
    flags
});

/// Within a lane, declaration order determines priority for new experiments.
pub static ENGINE_EXPERIMENTS: LazyLock<Vec<ExperimentSpec>> = LazyLock::new(|| {
    let mut experiments = boss_feature_flags::EXPERIMENT_REGISTRY.clone();
    experiments.extend(ENGINE_DECLARATIONS.iter().flat_map(|d| d.entries).filter_map(|entry| {
        if let FlagKind::ExperimentFlag(spec) = entry.kind {
            Some(spec)
        } else {
            None
        }
    }));
    experiments
});

pub static ENGINE_ROUTE_TRIALS: LazyLock<Vec<RouteTrialSpec>> = LazyLock::new(|| {
    let mut trials = boss_feature_flags::ROUTE_TRIAL_REGISTRY.clone();
    trials.extend(ENGINE_DECLARATIONS.iter().flat_map(|d| d.entries).filter_map(|entry| {
        if let FlagKind::RouteTrialFlag(spec) = entry.kind {
            Some(spec)
        } else {
            None
        }
    }));
    trials
});

pub static ENGINE_RETIRED_EXPERIMENTS: LazyLock<Vec<RetiredExperiment>> = LazyLock::new(|| {
    let mut retired = boss_feature_flags::RETIRED_EXPERIMENTS.to_vec();
    retired.extend_from_slice(boss_experiments::RETIRED_EXPERIMENTS);
    retired
});
