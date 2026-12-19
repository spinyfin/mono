//! Integration tests for the dispatch coordinator (`boss_engine_dispatch`)
//! driven against the engine's real lifecycle services, grouped by the concern
//! each module exercises. Admission modules live in
//! `core/tests/coordinator_admission/`
//! (`//tools/boss/engine/core:coordinator_admission_test`); shared fixtures
//! for the remaining recovery and launch modules live in [`helpers`].

mod answer_agent_positioning;
mod automation;
mod blocked_workspace;
mod conflict_workspace;
mod credential_failures;
mod dispatch;
mod execution_bookmarks;
mod execution_contracts;
mod helpers;
mod lease_retry;
mod live_writer_deferral;
mod positioning_refusal;
mod post_merge_review_dispatch;
mod pre_start_streak;
mod predecessor_lease_hold;
mod preserved_work;
mod progression_spawn;
mod recovery;
mod recovery_fresh_start;
mod recovery_restage;
mod review_batch_dispatch;
mod revision_gating;
mod spawn_failures;
mod stacked_restore_retry;
mod unverified_local_workers;
