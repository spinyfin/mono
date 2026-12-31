//! Wire-level types shared between `boss-engine` and the `boss` CLI.
//!
//! This module is a facade. Every type lives in a focused submodule below and
//! is re-exported here, so downstream code keeps importing from
//! `boss_protocol::types` (or the crate root) exactly as before.
//!
//! Field-ordering convention (applies to every struct in these submodules):
//!
//!   1. Identity fields first: `id`, `short_id`, primary FK identifiers.
//!
//!   2. Required (non-`Option`) fields, alphabetical within this group.
//!
//!   3. Optional (`Option<T>`) fields, alphabetical within this group.
//!
//! New struct *definitions* go in alphabetical order by type name within
//! their submodule. Both orderings reduce merge conflicts when adding new
//! structs or fields. Serde JSON and Swift Codable are both name-keyed, so
//! field order does not affect wire format.
//!
//! The pre-split file had drifted from the alphabetical ordering in places.
//! Splitting it preserved each type's existing relative order rather than
//! reshuffling, to keep the split reviewable as a pure move, so some
//! submodules are not strictly sorted yet.

mod answer_actions;
mod answer_labels;
mod attachment;
mod attention;
mod attention_report;
mod automation;
mod board;
mod cancel_provenance;
mod candidate;
mod ci;
mod comment;
mod common;
mod conflict_mismatch;
mod conflict_rules;
mod context;
mod coordinator_chat;
mod coordinator_guidance;
mod coordinator_handoff;
mod coordinator_threads;
mod cost_report;
mod creation_trigger;
mod decision;
mod dependency;
mod design_plan_merge_consent;
mod design_tree;
mod driver_coverage;
mod driver_quota;
mod driver_split;
mod driver_traffic_levels;
mod execution;
mod execution_query;
mod experiment_duration;
mod experiment_health;
mod experiment_readout;
mod experiment_verdict;
mod finding_disposition_report;
mod gatekeeper;
mod gatekeeper_bug;
mod gatekeeper_card_effects;
mod human_setup;
mod idea;
mod merge_click_history;
mod merge_head_bounce;
mod merge_intent;
mod merge_request_ended;
mod navigator;
mod non_blocking_review;
mod planner_run;
mod pr_diff;
mod pr_status;
mod probe;
mod product;
mod project;
mod proposal;
mod quota_calibration;
mod review_batch;
mod review_guide;
mod review_scope_report;
mod review_section;
mod review_yield;
mod route;
mod route_state;
mod stuck_report;
mod task;
mod usage_paging;
mod usage_report;
mod waste_report;
mod work_item;
mod work_item_history;
mod work_provenance;
mod worker_conversation;
mod worker_tier;

#[cfg(test)]
mod tests;

pub use answer_actions::*;
pub use answer_labels::*;
pub use attachment::*;
pub use attention::*;
pub use attention_report::*;
pub use automation::*;
pub use board::*;
pub use cancel_provenance::*;
pub use candidate::*;
pub use ci::*;
pub use comment::*;
pub use common::*;
pub use conflict_mismatch::*;
pub use conflict_rules::*;
pub use context::*;
pub use coordinator_chat::*;
pub use coordinator_guidance::*;
pub use coordinator_handoff::*;
pub use coordinator_threads::*;
pub use cost_report::*;
pub use creation_trigger::*;
pub use decision::*;
pub use dependency::*;
pub use design_plan_merge_consent::*;
pub use design_tree::*;
pub use driver_coverage::*;
pub use driver_quota::*;
pub use driver_split::*;
pub use driver_traffic_levels::*;
pub use execution::*;
pub use execution_query::*;
pub use experiment_duration::*;
pub use experiment_health::*;
pub use experiment_readout::*;
pub use experiment_verdict::*;
pub use finding_disposition_report::*;
pub use gatekeeper::*;
pub use gatekeeper_bug::*;
pub use gatekeeper_card_effects::*;
pub use human_setup::*;
pub use idea::*;
pub use merge_click_history::*;
pub use merge_head_bounce::*;
pub use merge_intent::*;
pub use merge_request_ended::*;
pub use navigator::*;
pub use non_blocking_review::*;
pub use planner_run::*;
pub use pr_diff::*;
pub use pr_status::*;
pub use probe::*;
pub use product::*;
pub use project::*;
pub use proposal::*;
pub use quota_calibration::*;
pub use review_batch::*;
pub use review_guide::*;
pub use review_scope_report::*;
pub use review_section::*;
pub use review_yield::*;
pub use route::*;
pub use route_state::*;
pub use stuck_report::*;
pub use task::*;
pub use usage_paging::*;
pub use usage_report::*;
pub use waste_report::*;
pub use work_item::*;
pub use work_item_history::*;
pub use work_provenance::*;
pub use worker_conversation::*;
pub use worker_tier::*;
