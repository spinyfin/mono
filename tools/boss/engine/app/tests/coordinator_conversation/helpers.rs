//! Re-export of the compiled app fixture prelude so each suite
//! module can keep `use super::*;`.

pub(crate) use std::sync::Mutex as StdMutex;

pub(crate) use boss_engine_app::app::test_api::*;
pub(crate) use boss_engine_app_test_support::prelude::*;
pub(crate) use boss_engine_merge_poller::MergeProbe;
pub(crate) use boss_protocol::WorkerTierDenialReason;
pub(crate) use boss_work_db::test_support::create_test_product;
