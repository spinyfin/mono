//! Final-program registry. Join every owning crate's declaration exactly once.

use std::sync::LazyLock;

use boss_feature_flags::{
    ExperimentSpec, FeatureFlagSpec, FlagDate, FlagDeclaration, FlagKind, KillSwitch, RetiredExperiment, RouteTrialSpec,
};

boss_feature_flags::declare_flags! {
    pub const DOCUMENT_ANSWER_PROPOSALS: KillSwitch = KillSwitch {
        name: "document_answer_proposals",
        category: "comments",
        description: "Allow owners to approve structured document answers through the document revision flow. Turn off to restore prose-only document answers: new document proposals are not stored, existing document proposal cards are hidden, and document approval is refused. Review-guide proposals are unchanged.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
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

    pub const DESCRIPTION_CHECKLIST_TICKING: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "description_checklist_ticking",
        category: "app",
        description: "Let a checklist item in a task description be ticked, changing only its `[ ]` to `[x]`. OFF refuses the tick and leaves the description to ordinary edits.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
    pub const PROJECT_PLAN_CORRECTION: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "project_plan_correction",
        category: "completion",
        description: "When a later change corrects a design whose plan was already approved, require the updated plan, hold unstarted tasks the correction touches, and update those tasks when the correcting PR merges. Default on; set false to restore the previous behaviour (`bossctl flags set project_plan_correction false`).",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
    /// Release terminal surfaces, tmux clients, and pseudo-terminals for
    /// off-screen agent panes after an idle delay. Off keeps every shown pane
    /// surface mounted until its worker detaches.
    pub const RELEASE_OFFSCREEN_TERMINAL_SURFACES: KillSwitch = KillSwitch {
        name: "release_offscreen_terminal_surfaces",
        category: "app",
        description: "Release terminal surfaces (and their tmux clients and pseudo-terminals) for agent panes that have been off screen past the idle delay, recreating them when shown again. Default on; turn off to keep every shown pane surface mounted until its worker detaches.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 2),
    };
}

pub const ENGINE_DECLARATIONS: &[FlagDeclaration] = &[
    FLAG_DECLARATION,
    boss_engine_runtime::conflict_remediation::FLAG_DECLARATION,
    boss_engine_completion::flags::FLAG_DECLARATION,
    boss_engine_merge_poller::FLAG_DECLARATION,
    boss_engine_merge_priority_label::FLAG_DECLARATION,
    boss_experiments::FLAG_DECLARATION,
    boss_work_db::flags::FLAG_DECLARATION,
    boss_engine_driver::flags::FLAG_DECLARATION,
    boss_engine_dispatch::flags::FLAG_DECLARATION,
    boss_work_db::human_setup::FLAG_DECLARATION,
    boss_rpc_reporting::FLAG_DECLARATION,
    boss_ci_log_reader::flags::FLAG_DECLARATION,
    boss_provider_stall::flags::FLAG_DECLARATION,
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
