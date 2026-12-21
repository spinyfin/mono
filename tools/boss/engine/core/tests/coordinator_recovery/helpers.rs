//! Re-export of the compiled coordinator fixture prelude so each suite
//! module can keep `use super::helpers::*;`.
//!
//! Shared fixture types live in `boss_engine_test_support::coordinator`; this
//! file is only the suite-local name.

pub(super) use boss_engine_test_support::coordinator::*;
