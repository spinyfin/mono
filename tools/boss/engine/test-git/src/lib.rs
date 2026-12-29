//! Shared git and jj repository fixtures for boss-engine test suites.

pub use test_git::{init_bare_repo_with_branch, init_repo_with_branch, try_init_repo_with_branch};

pub mod jj;
