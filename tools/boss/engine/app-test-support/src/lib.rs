//! Shared test-only fixtures for independent Boss app test suites.
//!
//! Re-exports the opaque [`TestServer`] API compiled into the app fixture
//! rlib so every suite shares one server-state type identity, plus the
//! engine fixture vocabulary suites already use for WorkDb helpers.

pub mod prelude;
pub mod server;

pub use server::*;

pub use boss_engine_app::app::test_api::proposal_prelude;
