//! Sharded integration suite for the `boss` CLI against an in-process engine.
//!
//! `capture.rs` stays its own target because `capture_jj_046_test` reruns that
//! binary via `twin_test` against the upgrade `jj`.

mod audit_effort;
mod blocked_reason_length_limit;
mod cost_driver_coverage;
mod cost_experiment_pruned_review_member;
mod cross_product_dependencies;
mod decision;
mod dependency_cycles;
mod description_guard;
mod editorial;
mod effort_and_model;
mod engine_ci_verbs;
mod engine_status;
mod execution_query;
mod external_tracker;
mod friendly_id;
mod ids_filter;
mod infer_product;
mod kiro_cost;
mod project_deps;
mod project_postmortem;
mod repo_resolution;
mod sandbox_socket;
mod short_id_resolution;
mod task_list_search;
mod task_show_runs;
