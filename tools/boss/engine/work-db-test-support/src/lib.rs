//! Test-only support crate linked against the production `boss_work_db` library.
//!
//! Downstream test targets that depend on the `work_db_test_support` Bazel alias
//! receive this crate as `boss_work_db`. `WorkDb` is therefore the production
//! type, and `boss_work_db::test_support` is this crate's fixture helpers.
//!
//! work-db's own unit-test crate still compiles a `#[cfg(test)]` copy of the
//! same helpers against its distinct `WorkDb` type. Cross-package `#[path]`
//! sharing is forbidden, so that in-crate copy stays next to those tests.

mod db_template;
mod fixtures;
mod helpers;
pub mod log_capture;
mod resources;
mod review_guide;
mod sqlite_vm_steps;
mod trace_log;

pub use boss_work_db::*;
pub use boss_work_db_fixtures::WorkDbFixtures;
pub use db_template::{open_db, open_with_cached_schema};
pub use fixtures::{
    TEST_REPO_REMOTE_URL, backdate_terminal_executions_for_test, clear_run_transcript_path_for_test,
    create_active_chore, create_execution_started_now, create_execution_started_secs_ago, create_old_execution,
    create_product, create_ready_chore_execution, create_spawned_execution, create_test_chore,
    create_test_chore_manual, create_test_product, create_test_product_named, create_test_product_with_repo,
    enable_autostart, finish_run_worker_pane_alive, force_branch_naming_for_test, force_completed_at_for_test,
    force_execution_status_for_test, force_updated_at_for_test, insert_host_capability,
    insert_terminal_execution_for_test, request_manual_execution, seed_daily_automation, start_tmux_run,
};
pub use helpers::{
    apply_review_verdict_without_freshness, execute_schema_change, guide_update_has_active_writer, is_lint_check,
    persona_lease_active, record_driver_credential_failure, review_guide_version_count, source_capture_error,
    tombstone_orphaned_remediation, validate_queue_ci_evidence, with_connection_held,
};
pub use resources::{install_peak_memory_report, rusage_cpu_seconds, rusage_max_rss};
pub use review_guide::{
    add_guide_comment, review_guide_source_packet, seed_published_guide, seed_review_guide_series,
    seed_review_guide_series_for_pr,
};
pub use sqlite_vm_steps::SqliteVmSteps;
pub use trace_log::TraceLog;

/// Fixture helpers. Re-exported at crate root as well, so both
/// `boss_work_db_test_support::open_db` and `boss_work_db::test_support::open_db`
/// (when this crate is aliased as `boss_work_db`) resolve.
pub mod test_support {
    pub use super::{
        SqliteVmSteps, TEST_REPO_REMOTE_URL, TraceLog, add_guide_comment, apply_review_verdict_without_freshness,
        backdate_terminal_executions_for_test, clear_run_transcript_path_for_test, create_active_chore,
        create_execution_started_now, create_execution_started_secs_ago, create_old_execution, create_product,
        create_ready_chore_execution, create_spawned_execution, create_test_chore, create_test_chore_manual,
        create_test_product, create_test_product_named, create_test_product_with_repo, enable_autostart,
        execute_schema_change, finish_run_worker_pane_alive, force_branch_naming_for_test, force_completed_at_for_test,
        force_execution_status_for_test, force_updated_at_for_test, guide_update_has_active_writer,
        insert_host_capability, insert_terminal_execution_for_test, install_peak_memory_report, is_lint_check,
        log_capture, open_db, open_with_cached_schema, persona_lease_active, record_driver_credential_failure,
        request_manual_execution, review_guide_source_packet, review_guide_version_count, rusage_cpu_seconds,
        rusage_max_rss, seed_daily_automation, seed_published_guide, seed_review_guide_series,
        seed_review_guide_series_for_pr, set_before_packet_read_hook, source_capture_error, start_tmux_run,
        tombstone_orphaned_remediation, validate_queue_ci_evidence, with_connection_held,
    };
}

use boss_protocol::{ProposalKind, ProposalState};
use boss_work_db::{SubmitWorkerProposalInput, WorkDb};

/// Submit and assert an applied `PrCreated` proposal against a production [`WorkDb`].
pub fn report_pr_created(db: &WorkDb, execution_id: &str, pr_url: &str) {
    let execution = db.get_execution(execution_id).unwrap();
    let report = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: &execution.work_item_id,
            kind: ProposalKind::PrCreated,
            payload_json: &serde_json::json!({"pr_url": pr_url}).to_string(),
            idempotency_key: "published-pr",
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        report.proposal.state,
        ProposalState::Applied,
        "{:?}",
        report.proposal.decision_reason
    );
}
