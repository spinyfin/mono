//! Small test-only support crate linked against the production `boss_work_db`
//! library.
//!
//! Downstream test targets that depend on this crate share the production
//! `WorkDb` type instead of compiling a second `work_db_test_support` variant
//! of `boss_work_db` with `feature = "test-support"`.
//!
//! # Temporary compatibility duplication
//!
//! Legacy `boss_work_db::test_support` and `boss_work_db::FakePrStateChecker`
//! remain inside `tools/boss/engine/work-db` (gated behind `test-support`)
//! while unmigrated downstream crates and their `*_test_support` compatibility
//! libraries still link against `//tools/boss/engine/work-db:work_db_test_support`.
//! The helpers here intentionally mirror that subset against the production
//! `WorkDb` type so migrated and unmigrated targets never mix incompatible
//! `WorkDb` types. Once all consumers migrate off `work_db_test_support`, the
//! legacy duplicate helpers and `work_db_test_support` target can be removed.

mod db_template;
mod fixtures;
pub mod log_capture;
mod pr_state;
mod review_guide;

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
