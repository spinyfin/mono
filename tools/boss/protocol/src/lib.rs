//! Wire-level types shared between `boss-engine` and the `boss` CLI.
//!
//! Anything that goes over the engine's frontend socket — both the
//! request/response envelope and the data shapes those carry — lives in this
//! crate so that engine and clients link against the same types.

mod board_population;
mod capture;
mod dispatch_focus;
mod dispatch_halt;
mod doing_section;
mod done_history;
mod done_sections;
mod engine_app;
mod execution_experiments;
pub use execution_experiments::*;
mod health_wire;
mod home_retention;
mod host_registry_wire;
mod hosted_pane_status;
mod live_status_debug;
mod live_worker_state;
mod metrics_wire;
pub mod planner;
mod queued_dispatch;
mod request_contract;
pub mod rpc;
mod tmux_worker_status;
mod types;
mod wire;
mod work_item_id;
pub mod work_tree_delta;
mod worker_event;
pub mod worker_identity;
pub mod worker_live_delta;
mod worker_names;

pub use board_population::*;
pub use capture::*;
pub use dispatch_focus::*;
pub use dispatch_halt::*;
pub use doing_section::*;
pub use done_history::*;
pub use done_sections::*;
pub use engine_app::*;
pub use health_wire::*;
pub use home_retention::{HomeRetentionSweepOutcome, home_display_labels};
pub use host_registry_wire::*;
pub use hosted_pane_status::*;
pub use live_status_debug::*;
pub use live_worker_state::*;
pub use metrics_wire::*;
pub use planner::{
    ApplyResult, Confidence, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS, PlanEntryContinuation, PlannerOutput, ProjectPlan,
    ProjectPlanConvergence, ProjectPlanConvergenceSummary, ProjectPlanEditorialReview, ProjectPlanEntry,
    ProjectPlanExistingTask, ProjectPlanGeneratedDeletions, ProjectPlanProposalPayload, ProjectPlanRecord,
    ProjectPlanReviewRound, ProjectPlanReviewStatus, ProjectPlanReviewVerdict, ProjectPlanSimplerApproach,
    ProjectPlanSize, ProjectPlanValidationContext, ProposedEdge, ProposedMergeOrderHint, ProposedTask,
};
pub use queued_dispatch::*;
pub use request_contract::{
    AdmissionLane, CoordinatorAccess, ProgressionAccess, ReplayContract, RequestContract, WorkerAccess, WorkerRedirect,
    request_contract,
};
pub use tmux_worker_status::*;
pub use types::*;
pub use wire::*;
pub use work_item_id::{
    WORK_ITEM_ID_AMBIGUOUS_MARKER, WORK_ITEM_ID_NOT_FOUND_MARKER, WORK_ITEM_ID_VALUE_NAME, WorkItemSelector,
    is_friendly_work_item_selector, is_typed_work_item_id, parse_short_id_number, parse_work_item_selector,
    short_id_wire_form,
};
pub use worker_event::*;
pub use worker_names::*;

/// Default retention bounds shared by the engine passes and `bossctl --help`.
///
/// The engine's retention crates re-export these constants under their
/// historical names, so the command-line defaults and the policy an engine
/// pass applies cannot drift apart.
pub mod retention_defaults {
    pub mod home {
        /// Default retention window shared by the driver-home sweeps.
        pub const DEFAULT_MAX_AGE_DAYS: u64 = 14;
        /// Default total-bytes backstop shared by the driver-home sweeps.
        pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;
    }

    pub mod attachments {
        /// Default retention window for stored evidence.
        pub const DEFAULT_MAX_AGE_DAYS: u64 = 90;
        /// Default total-bytes backstop across retained blobs.
        pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
    }

    pub mod execution {
        /// Default age bound for pruning terminal `work_executions` rows.
        pub const DEFAULT_MAX_AGE_SECS: i64 = 14 * 24 * 60 * 60;
        /// Default diagnostics floor per work item.
        pub const DEFAULT_KEEP_PER_WORK_ITEM: u32 = 5;
    }
}
