//! Shared test-only fixtures for independent Boss engine test suites.
//!
//! Re-exports the runtime fixture vocabulary (`open_db`, coordinator
//! constructors, contract test doubles, and DB entity builders) from
//! `boss_engine_runtime::test_support` so all suites share one compiled
//! fixture graph and unified Rust type identities, and provides the common
//! coordinator fixtures in [`coordinator`].

pub mod coordinator;

/// File-backed seeds shared with the runtime-private storage cases.
pub use boss_engine_runtime::test_support::storage;

pub use boss_engine_runtime::test_support::*;

pub mod frontend;
