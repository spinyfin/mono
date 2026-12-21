//! Coordinator handoff metadata stored on WorkDb.
use anyhow::{Context, Result};
use boss_engine_storage_values::{CoordinatorHandoff, HandoffState};

use crate::*;

/// Metadata key holding the JSON-encoded [`CoordinatorHandoff`].
pub const HANDOFF_METADATA_KEY: &str = "coordinator.handoff";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the stored handoff. Never errors: every failure mode is a
    /// [`HandoffState`] variant so callers cannot accidentally treat a
    /// read failure as "nothing stored".
    pub fn coordinator_handoff_state(&self) -> HandoffState {
        match self.get_metadata(HANDOFF_METADATA_KEY) {
            Ok(None) => HandoffState::Missing,
            Ok(Some(raw)) => match serde_json::from_str::<CoordinatorHandoff>(&raw) {
                Ok(handoff) => HandoffState::Present(handoff),
                Err(error) => {
                    HandoffState::Unreadable(format!("stored coordinator handoff is not valid JSON: {error}"))
                }
            },
            Err(error) => HandoffState::Unreadable(format!("could not read stored coordinator handoff: {error:#}")),
        }
    }

    /// Replace the stored handoff. `body` must already have passed
    /// validation in the caller.
    pub fn set_coordinator_handoff(
        &self,
        body: &str,
        writer_spawn_token: &str,
        now_epoch_secs: i64,
    ) -> Result<CoordinatorHandoff> {
        let handoff = CoordinatorHandoff {
            write_id: (self.token_generator)(),
            body: body.to_owned(),
            written_at: now_epoch_secs,
            writer_spawn_token: writer_spawn_token.to_owned(),
        };
        let raw = serde_json::to_string(&handoff).context("encoding coordinator handoff")?;
        self.set_metadata(HANDOFF_METADATA_KEY, &raw)
            .context("persisting coordinator handoff")?;
        Ok(handoff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NOW: i64 = 1_756_800_000;

    #[test]
    fn state_distinguishes_missing_present_and_unreadable() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        assert_eq!(db.coordinator_handoff_state(), HandoffState::Missing);

        let written = db.set_coordinator_handoff("- fact", "token-a", NOW).unwrap();
        assert_eq!(db.coordinator_handoff_state(), HandoffState::Present(written));

        db.set_metadata(HANDOFF_METADATA_KEY, "{not json").unwrap();
        match db.coordinator_handoff_state() {
            HandoffState::Unreadable(reason) => assert!(reason.contains("not valid JSON"), "got: {reason}"),
            other => panic!("corrupt value must read as Unreadable, got {other:?}"),
        }
    }
}
