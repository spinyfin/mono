//! Small test-only support crate linked against the production `boss_work_db`
//! library.
//!
//! This crate is a fixture facade over the production `WorkDb`. Downstream
//! test targets that depend on it share that type, including consumers of the
//! `work_db_test_support` Bazel alias.
//!
//! `boss_work_db::test_support` carries overlapping fixture helpers, and both
//! operate on the same `WorkDb` type, so a caller can mix them. The overlap is
//! redundant and could be folded into one of the two crates in a later change.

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
