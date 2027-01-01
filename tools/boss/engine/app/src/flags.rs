//! Final-program registry. Join every owning crate's declaration exactly once.

use std::sync::LazyLock;

use boss_feature_flags::{
    ExperimentSpec, FeatureFlagSpec, FlagDate, FlagDeclaration, FlagKind, KillSwitch, LastingOption, RetiredExperiment,
    RouteTrialSpec, kill_switches_in,
};

boss_feature_flags::declare_flags! {
    /// Operational pause switch for automatic 7-day kill-switch cleanup task
    /// creation during merge freezes.
    pub const AUTO_FLAG_CLEANUP: LastingOption = LastingOption {
        name: "auto_flag_cleanup",
        category: "coordinator",
        description: "File batched kill-switch cleanup chores after seven continuous days on.",
        default_enabled: true,
        capability_id: None,
        keep_reason: "Operational pause switch for automatic 7-day kill-switch cleanup task creation during merge freezes.",
    };
    pub const HUMAN_TASK_PLACEMENT: KillSwitch = KillSwitch {
        name: "human_task_placement",
        category: "coordinator",
        description: "Place unfinished, unparked human-driven root tasks with no unfinished dependency in Review > Needs Attention and refuse dragging them to Doing or Backlog. Default on; turn off to restore previous placement and drag behaviour.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2026, 12, 31),
    };
    /// Automatically create a revision (or chore) for each document comment
    /// classified as a revision. Off leaves classified revision comments waiting
    /// for an explicit Revise or Retry click; review-guide comments always
    /// accumulate for Revise PR.
    pub const AUTO_COMMENT_REVISION: KillSwitch = KillSwitch {
        name: "auto_comment_revision",
        category: "comments",
        description: "Automatically create a revision (or chore) for each document comment classified as a revision. DEFAULT ON. Kill switch: set false to leave classified revision comments waiting for an explicit Revise or Retry click; review-guide comments always accumulate for Revise PR.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2026, 12, 31),
    };
}

pub const ENGINE_DECLARATIONS: &[FlagDeclaration] = &[
    FLAG_DECLARATION,
    boss_experiments::FLAG_DECLARATION,
    boss_work_db::human_setup::FLAG_DECLARATION,
];

/// Typed kill switches from every joined declaration. The sweep and the
/// integrity test read this list; legacy kill switches are classified in
/// `boss_feature_flags::CLASSIFIED_LEGACY_KILL_SWITCHES`.
pub static ENGINE_TYPED_KILL_SWITCHES: LazyLock<Vec<KillSwitch>> =
    LazyLock::new(|| kill_switches_in(ENGINE_DECLARATIONS));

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
