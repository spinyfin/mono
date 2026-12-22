//! Shared test-only worker fixtures for Boss app suites and private app tests.
//!
//! The fixtures depend on narrow service traits, so an in-crate app test can
//! reuse them without linking a second copy of the app. The opaque test server
//! implements these traits in the app fixture library.

pub mod prelude;
pub mod probe_helpers;
pub mod tmux_stub;
pub mod worker_fixture;
pub mod worker_helpers;
pub mod worker_shared;
