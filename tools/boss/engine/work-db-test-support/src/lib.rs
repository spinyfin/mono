//! Small test-only support crate linked against the production `boss_work_db`
//! library.
//!
//! Downstream test targets that depend on this crate share the production
//! `WorkDb` type, including consumers of the legacy `work_db_test_support`
//! Bazel alias.
//!
//! # Temporary compatibility duplication
//!
//! Legacy `boss_work_db::test_support` and `boss_work_db::FakePrStateChecker`
//! remain inside `tools/boss/engine/work-db` as hidden, unconditionally compiled
//! support. The helpers here intentionally retain their existing API for
//! migrated consumers. Both support paths now use the same `WorkDb` type;
//! consolidating these duplicate helpers no longer requires a staged type
//! migration.

mod db_template;
mod fixtures;
pub mod log_capture;
mod pr_state;
mod review_guide;
mod sqlite_vm_steps;

pub use boss_work_db_fixtures::WorkDbFixtures;
pub use db_template::open_db;
pub use fixtures::{
    TEST_REPO_REMOTE_URL, create_active_chore, create_product, create_ready_chore_execution, create_test_chore,
    create_test_chore_manual, create_test_product, create_test_product_named, create_test_product_with_repo,
    enable_autostart, force_execution_status_for_test, insert_host_capability,
};
pub use pr_state::FakePrStateChecker;
pub use review_guide::{
    add_guide_comment, review_guide_source_packet, seed_published_guide, seed_review_guide_series,
    seed_review_guide_series_for_pr,
};
pub use sqlite_vm_steps::SqliteVmSteps;
