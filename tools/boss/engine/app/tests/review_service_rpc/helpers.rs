//! Re-export of the compiled app fixture prelude so each suite
//! module can keep `use super::*;`.

pub(crate) use boss_engine_app::app::test_api::*;
pub(crate) use boss_engine_app_test_support::prelude::*;
pub(crate) use serde_json::json;
pub(crate) use tokio::io::AsyncWriteExt;
