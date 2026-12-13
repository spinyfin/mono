//! Wire-level types shared between `boss-engine` and the `boss` CLI.
//!
//! Anything that goes over the engine's frontend socket — both the
//! request/response envelope and the data shapes those carry — lives in this
//! crate so that engine and clients link against the same types.

mod board_population;
mod boothby;
pub mod dedup;
mod dispatch_focus;
mod doing_section;
mod done_sections;
mod engine_app;
mod execution_experiments;
pub use execution_experiments::*;
mod health_wire;
mod host_registry_wire;
mod hosted_pane_status;
mod live_status_debug;
mod live_worker_state;
mod metrics_wire;
pub mod planner;
mod queued_dispatch;
mod request_contract;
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
pub use boothby::*;
pub use dedup::{
    AttentionBrief, CANDIDATE_ID, CanonicalEdit, DedupDecision, DedupInput, DedupVerdict, EditableField, WorkItemBrief,
    dedup_decision_schema,
};
pub use dispatch_focus::*;
pub use doing_section::*;
pub use done_sections::*;
pub use engine_app::*;
pub use health_wire::*;
pub use host_registry_wire::*;
pub use hosted_pane_status::*;
pub use live_status_debug::*;
pub use live_worker_state::*;
pub use metrics_wire::*;
pub use planner::{
    ApplyResult, Confidence, DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS, DocRef, PlannerInput, PlannerOutput,
    ProductContext, ProjectContext, ProjectPlan, ProjectPlanEditorialReview, ProjectPlanEntry, ProjectPlanExistingTask,
    ProjectPlanGeneratedDeletions, ProjectPlanProposalPayload, ProjectPlanRecord, ProjectPlanReviewRound,
    ProjectPlanReviewStatus, ProjectPlanReviewVerdict, ProjectPlanValidationContext, ProposedEdge,
    ProposedMergeOrderHint, ProposedTask, TaskBrief, planner_output_schema,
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
