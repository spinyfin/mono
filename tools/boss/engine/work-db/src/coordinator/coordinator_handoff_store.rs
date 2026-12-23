//! Coordinator handoff metadata stored on WorkDb.
use anyhow::{Context, Result};
use boss_engine_storage_values::{CoordinatorHandoff, HandoffState};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::*;

/// Metadata key holding the JSON-encoded [`CoordinatorHandoff`].
pub const HANDOFF_METADATA_KEY: &str = "coordinator.handoff";

/// Result of a compare-and-swap handoff write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffWriteOutcome {
    Written(CoordinatorHandoff),
    Conflict {
        current_write_id: String,
        current_body: String,
    },
}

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

    /// Replace the stored handoff unconditionally as `main`. `body` must
    /// already have passed validation in the caller.
    pub fn set_coordinator_handoff(
        &self,
        body: &str,
        writer_spawn_token: &str,
        now_epoch_secs: i64,
    ) -> Result<CoordinatorHandoff> {
        match self.set_coordinator_handoff_for_instance(
            body,
            writer_spawn_token,
            crate::MAIN_COORDINATOR_INSTANCE_ID,
            now_epoch_secs,
            None,
        )? {
            HandoffWriteOutcome::Written(handoff) => Ok(handoff),
            HandoffWriteOutcome::Conflict { .. } => {
                unreachable!("unconditional handoff write cannot conflict")
            }
        }
    }

    /// Replace the stored handoff inside an `IMMEDIATE` transaction, optionally
    /// checking `expected_write_id` for compare-and-swap across concurrent
    /// coordinator instances.
    ///
    /// When `expected_write_id` is `Some(expected)`:
    /// - Missing or unreadable storage matches only `expected == ""`.
    /// - Present storage matches only when `existing.write_id == expected`.
    ///
    /// On a successful write, the writer's `last_delivered_handoff_write_id`
    /// advances atomically inside the same transaction so the writer does not
    /// receive a sibling delta or conflict with its own write.
    pub fn set_coordinator_handoff_for_instance(
        &self,
        body: &str,
        writer_spawn_token: &str,
        writer_instance_id: &str,
        now_epoch_secs: i64,
        expected_write_id: Option<&str>,
    ) -> Result<HandoffWriteOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(expected) = expected_write_id {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    [HANDOFF_METADATA_KEY],
                    |row| row.get(0),
                )
                .optional()?;
            match existing {
                None => {
                    if !expected.is_empty() {
                        return Ok(HandoffWriteOutcome::Conflict {
                            current_write_id: String::new(),
                            current_body: String::new(),
                        });
                    }
                }
                Some(raw) => match serde_json::from_str::<CoordinatorHandoff>(&raw) {
                    Ok(current) if current.write_id != expected => {
                        return Ok(HandoffWriteOutcome::Conflict {
                            current_write_id: current.write_id,
                            current_body: current.body,
                        });
                    }
                    Ok(_) => {}
                    Err(_) if !expected.is_empty() => {
                        return Ok(HandoffWriteOutcome::Conflict {
                            current_write_id: String::new(),
                            current_body: String::new(),
                        });
                    }
                    Err(_) => {}
                },
            }
        }
        let handoff = CoordinatorHandoff {
            write_id: (self.token_generator)(),
            body: body.to_owned(),
            written_at: now_epoch_secs,
            writer_spawn_token: writer_spawn_token.to_owned(),
            writer_instance_id: writer_instance_id.to_owned(),
        };
        let raw = serde_json::to_string(&handoff).context("encoding coordinator handoff")?;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![HANDOFF_METADATA_KEY, raw],
        )
        .context("persisting coordinator handoff")?;
        if !writer_spawn_token.is_empty() {
            let delivered_key = super::coordinator_tmux::handoff_last_delivered_key(writer_instance_id);
            let delivered_value =
                super::coordinator_tmux::encode_last_delivered_handoff(writer_spawn_token, &handoff.write_id)?;
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![delivered_key, delivered_value],
            )?;
        }
        tx.commit()?;
        Ok(HandoffWriteOutcome::Written(handoff))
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
        assert_eq!(written.writer_instance_id, "main");
        assert_eq!(db.coordinator_handoff_state(), HandoffState::Present(written));

        db.set_metadata(HANDOFF_METADATA_KEY, "{not json").unwrap();
        match db.coordinator_handoff_state() {
            HandoffState::Unreadable(reason) => assert!(reason.contains("not valid JSON"), "got: {reason}"),
            other => panic!("corrupt value must read as Unreadable, got {other:?}"),
        }
    }

    #[test]
    fn cas_write_rejects_stale_expected_write_id_and_advances_writer_cursor() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let conflict = db
            .set_coordinator_handoff_for_instance("- fact", "tok-a", "main", NOW, Some("stale"))
            .unwrap();
        assert_eq!(
            conflict,
            HandoffWriteOutcome::Conflict {
                current_write_id: String::new(),
                current_body: String::new(),
            }
        );
        let HandoffWriteOutcome::Written(first) = db
            .set_coordinator_handoff_for_instance("- first", "tok-a", "main", NOW, Some(""))
            .unwrap()
        else {
            panic!("empty expected_write_id should match missing handoff");
        };
        assert_eq!(
            db.coordinator_last_delivered_handoff_write_id("main", "tok-a")
                .unwrap()
                .as_deref(),
            Some(first.write_id.as_str())
        );
        let conflict = db
            .set_coordinator_handoff_for_instance("- stale overwrite", "tok-b", "device:phone", NOW + 1, Some(""))
            .unwrap();
        assert_eq!(
            conflict,
            HandoffWriteOutcome::Conflict {
                current_write_id: first.write_id.clone(),
                current_body: "- first".to_owned(),
            }
        );
        let HandoffWriteOutcome::Written(second) = db
            .set_coordinator_handoff_for_instance("- merged", "tok-b", "device:phone", NOW + 2, Some(&first.write_id))
            .unwrap()
        else {
            panic!("matching expected_write_id should succeed");
        };
        assert_eq!(second.writer_instance_id, "device:phone");
        assert_ne!(second.write_id, first.write_id);
        assert_eq!(
            db.coordinator_last_delivered_handoff_write_id("device:phone", "tok-b")
                .unwrap()
                .as_deref(),
            Some(second.write_id.as_str())
        );
    }

    #[test]
    fn legacy_json_without_writer_instance_id_defaults_to_main() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.set_metadata(
            HANDOFF_METADATA_KEY,
            r#"{"write_id":"w1","body":"- fact","written_at":1756800000,"writer_spawn_token":"tok"}"#,
        )
        .unwrap();
        match db.coordinator_handoff_state() {
            HandoffState::Present(h) => assert_eq!(h.writer_instance_id, "main"),
            other => panic!("expected Present, got {other:?}"),
        }
    }
}
