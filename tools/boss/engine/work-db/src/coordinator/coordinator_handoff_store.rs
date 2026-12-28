//! Coordinator handoff metadata stored on WorkDb.
use anyhow::{Context, Result};
use boss_engine_storage_values::{CoordinatorHandoff, HandoffState};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::*;

/// Metadata key holding the JSON-encoded [`CoordinatorHandoff`].
pub const HANDOFF_METADATA_KEY: &str = "coordinator.handoff";
/// Metadata key holding the unretired v1 handoff record verbatim.
pub const V1_CARRYOVER_METADATA_KEY: &str = "coordinator.handoff.v1_carryover";
/// Metadata key tracking `"active"` or `"retired"` state of [`V1_CARRYOVER_METADATA_KEY`].
pub const V1_CARRYOVER_STATE_KEY: &str = "coordinator.handoff.v1_carryover_state";
/// Metadata key holding the immediate/retired backup of the v1 handoff record.
pub const V1_ARCHIVE_METADATA_KEY: &str = "coordinator.handoff.v1_archive";
/// Metadata key recording the last `write_id` written by the v2 rollback mirror.
pub const LAST_V2_MIRROR_WRITE_ID_KEY: &str = "coordinator.handoff.last_v2_mirror_write_id";
/// Metadata key holding `main`'s private session notes: what it saved with
/// `boss handoff write` before a reset, private to the next `main` session.
pub const MAIN_WORKING_NOTES_KEY: &str = "coordinator.working_notes.main";
/// Metadata key holding the recoverable copy of [`MAIN_WORKING_NOTES_KEY`] as it
/// stood when an off-mode `coordinator.handoff` edit superseded it.
pub const MAIN_WORKING_NOTES_ARCHIVE_KEY: &str = "coordinator.working_notes.main.superseded";

/// Metadata key for the handoff body belonging to `instance_id`. For `main`
/// this is [`HANDOFF_METADATA_KEY`]; for a secondary it is
/// `coordinator.instance.<id>.handoff` so an idle-reap write cannot overwrite
/// main's record.
pub fn instance_handoff_metadata_key(instance_id: &str) -> String {
    super::coordinator_tmux::instance_handoff_key(instance_id)
}

/// Metadata key for private reset / pre-upgrade `boss handoff write` notes
/// while `coordinator_structured_handoff` is enabled. Isolates `main` resets
/// from `v1_carryover` and keeps secondaries on `coordinator.instance.<id>.handoff`.
pub fn private_reset_notes_metadata_key(instance_id: &str) -> String {
    if instance_id == crate::MAIN_COORDINATOR_INSTANCE_ID {
        MAIN_WORKING_NOTES_KEY.to_owned()
    } else {
        instance_handoff_metadata_key(instance_id)
    }
}

/// Result of a compare-and-swap handoff write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffWriteOutcome {
    Written(CoordinatorHandoff),
    Conflict {
        current_write_id: String,
        current_body: String,
    },
}

/// What a successor session of a coordinator instance is handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuccessorHandoff {
    pub state: HandoffState,
    /// The global write id the successor's first compare-and-swap should
    /// expect. `None` when nothing can be assumed.
    pub cas_cursor: Option<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the stored handoff. Never errors: every failure mode is a
    /// [`HandoffState`] variant so callers cannot accidentally treat a
    /// read failure as "nothing stored".
    pub fn coordinator_handoff_state(&self) -> HandoffState {
        self.coordinator_handoff_state_at(HANDOFF_METADATA_KEY)
    }

    /// Handoff stored under this instance's own key. For `main` that is the
    /// global record; for a secondary it is the idle-reap body, or
    /// [`HandoffState::Missing`] when this instance has never written one.
    pub fn coordinator_handoff_state_for_instance(&self, instance_id: &str) -> HandoffState {
        self.coordinator_handoff_state_at(&instance_handoff_metadata_key(instance_id))
    }

    /// Private reset / pre-upgrade `boss handoff write` notes stored for `instance_id`
    /// while `coordinator_structured_handoff` is enabled.
    pub fn coordinator_reset_notes_state(&self, instance_id: &str) -> HandoffState {
        let read = || -> Result<HandoffState> {
            let mut conn = self.connect()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let state = super::working_notes::working_notes_state_in_tx(&tx, instance_id)?;
            tx.commit()?;
            Ok(state)
        };
        read().unwrap_or_else(|error| HandoffState::Unreadable(format!("reading coordinator working notes: {error:#}")))
    }

    /// Persist a legacy/reset `boss handoff write` strictly to `instance_id`'s
    /// private metadata key (`coordinator.working_notes.main` for `main`,
    /// `coordinator.instance.<id>.handoff` for secondaries) without modifying
    /// `v1_carryover` or `v1_carryover_state`. For `main`, reconciles any
    /// unmigrated v1 record first and refreshes the `coordinator.handoff`
    /// rollback mirror.
    pub fn set_coordinator_reset_notes(
        &self,
        body: &str,
        writer_spawn_token: &str,
        writer_instance_id: &str,
        now_epoch_secs: i64,
    ) -> Result<(
        CoordinatorHandoff,
        super::shared_facts::V1ReconcileOutcome,
        Option<CoordinatorHandoff>,
    )> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let reconcile = if writer_instance_id == crate::MAIN_COORDINATOR_INSTANCE_ID {
            super::shared_facts::reconcile_v1_handoff_in_tx(&tx, now_epoch_secs)?
        } else {
            super::shared_facts::V1ReconcileOutcome::Unchanged
        };
        let note = CoordinatorHandoff {
            write_id: (self.token_generator)(),
            body: body.to_owned(),
            written_at: now_epoch_secs,
            writer_spawn_token: writer_spawn_token.to_owned(),
            writer_instance_id: writer_instance_id.to_owned(),
        };
        super::working_notes::write_working_notes_in_tx(&tx, &note)?;
        let mirror = if writer_instance_id == crate::MAIN_COORDINATOR_INSTANCE_ID
            && !matches!(reconcile, super::shared_facts::V1ReconcileOutcome::Unreadable(_))
        {
            super::shared_facts::rebuild_v2_mirror_in_tx(
                &tx,
                self.token_generator.as_ref(),
                writer_spawn_token,
                writer_instance_id,
                now_epoch_secs,
            )?
        } else {
            None
        };
        tx.commit()?;
        Ok((note, reconcile, mirror))
    }

    /// The handoff for the session of `instance_id` that replaces the one
    /// holding `replaced_spawn_token`. A secondary's idle-reap note counts
    /// only while the replaced session is the one that wrote it; otherwise
    /// the global record is current. Start briefs and `handoff show` both
    /// read through here so they agree.
    ///
    /// The cursor is always a global write id, because that is what later
    /// writes are compared against. For an idle-reap note it is the last
    /// global write its author had seen.
    pub fn coordinator_successor_handoff(
        &self,
        instance_id: &str,
        replaced_spawn_token: Option<&str>,
    ) -> SuccessorHandoff {
        if instance_id != crate::MAIN_COORDINATOR_INSTANCE_ID {
            match self.coordinator_handoff_state_for_instance(instance_id) {
                HandoffState::Present(note) if replaced_spawn_token == Some(note.writer_spawn_token.as_str()) => {
                    return SuccessorHandoff {
                        state: HandoffState::Present(note),
                        cas_cursor: self
                            .get_metadata(&super::coordinator_tmux::handoff_seen_global_key(instance_id))
                            .ok()
                            .flatten(),
                    };
                }
                state @ HandoffState::Unreadable(_) => {
                    return SuccessorHandoff {
                        state,
                        cas_cursor: None,
                    };
                }
                HandoffState::Present(_) | HandoffState::Missing => {}
            }
        }
        let state = self.coordinator_handoff_state();
        let cas_cursor = match &state {
            HandoffState::Present(handoff) => Some(handoff.write_id.clone()),
            HandoffState::Missing => Some(String::new()),
            HandoffState::Unreadable(_) => None,
        };
        SuccessorHandoff { state, cas_cursor }
    }

    fn coordinator_handoff_state_at(&self, key: &str) -> HandoffState {
        match self.get_metadata(key) {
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
        self.set_coordinator_handoff_at_key(
            HANDOFF_METADATA_KEY,
            body,
            writer_spawn_token,
            writer_instance_id,
            now_epoch_secs,
            expected_write_id,
        )
    }

    /// Unconditional write of an idle-reap handoff onto this instance's own
    /// key. A secondary does not replace [`HANDOFF_METADATA_KEY`], so main's
    /// facts stay put. Skips compare-and-swap: idle-reap is not a sibling
    /// merge.
    pub fn set_coordinator_idle_reap_handoff(
        &self,
        body: &str,
        writer_spawn_token: &str,
        writer_instance_id: &str,
        now_epoch_secs: i64,
    ) -> Result<CoordinatorHandoff> {
        match self.set_coordinator_handoff_at_key(
            &instance_handoff_metadata_key(writer_instance_id),
            body,
            writer_spawn_token,
            writer_instance_id,
            now_epoch_secs,
            None,
        )? {
            HandoffWriteOutcome::Written(handoff) => Ok(handoff),
            HandoffWriteOutcome::Conflict { .. } => {
                unreachable!("unconditional idle-reap handoff write cannot conflict")
            }
        }
    }

    fn set_coordinator_handoff_at_key(
        &self,
        metadata_key: &str,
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
                .query_row("SELECT value FROM metadata WHERE key = ?1", [metadata_key], |row| {
                    row.get(0)
                })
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
            params![metadata_key, raw],
        )
        .context("persisting coordinator handoff")?;
        let writes_global = metadata_key == HANDOFF_METADATA_KEY;
        if writer_instance_id != crate::MAIN_COORDINATOR_INSTANCE_ID {
            if writes_global {
                // A normal write supersedes this instance's idle-reap note.
                tx.execute(
                    "DELETE FROM metadata WHERE key = ?1",
                    [instance_handoff_metadata_key(writer_instance_id)],
                )?;
            } else {
                // Keep what the author had seen of the global record, for
                // the successor's compare-and-swap cursor.
                let seen = tx
                    .query_row(
                        "SELECT value FROM metadata WHERE key = ?1",
                        [super::coordinator_tmux::handoff_last_delivered_key(writer_instance_id)],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|raw| super::coordinator_tmux::last_delivered_for(&raw, writer_spawn_token))
                    .unwrap_or_default();
                tx.execute(
                    "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![
                        super::coordinator_tmux::handoff_seen_global_key(writer_instance_id),
                        seen
                    ],
                )?;
            }
        }
        if writes_global && !writer_spawn_token.is_empty() {
            let delivered_key = super::coordinator_tmux::handoff_last_delivered_key(writer_instance_id);
            let delivered_value = super::coordinator_tmux::encode_last_delivered_handoff(
                writer_spawn_token,
                &handoff.write_id,
                Some(&handoff.body),
            )?;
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
            db.coordinator_last_delivered_handoff("device:phone", "tok-b").unwrap(),
            Some(super::super::DeliveredHandoff {
                write_id: second.write_id.clone(),
                body: Some("- merged".to_owned()),
                notified_write_id: None,
                notified_body: None,
            })
        );
    }

    #[test]
    fn legacy_last_delivered_without_body_keeps_write_id_with_none_body() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.set_metadata(
            &super::super::coordinator_tmux::handoff_last_delivered_key("main"),
            r#"{"spawn_token":"tok-a","write_id":"w-legacy"}"#,
        )
        .unwrap();
        assert_eq!(
            db.coordinator_last_delivered_handoff("main", "tok-a").unwrap(),
            Some(super::super::DeliveredHandoff {
                write_id: "w-legacy".to_owned(),
                body: None,
                notified_write_id: None,
                notified_body: None,
            })
        );
        assert_eq!(
            db.coordinator_last_delivered_handoff_write_id("main", "tok-a")
                .unwrap()
                .as_deref(),
            Some("w-legacy")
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

    #[test]
    fn idle_reap_handoff_does_not_overwrite_the_global_record() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let global = db.set_coordinator_handoff("- main fact", "token-main", NOW).unwrap();
        let secondary = db
            .set_coordinator_idle_reap_handoff("- secondary fact", "token-phone", "device:phone", NOW + 1)
            .unwrap();
        assert_eq!(secondary.writer_instance_id, "device:phone");
        assert_eq!(secondary.body, "- secondary fact");
        assert_ne!(secondary.write_id, global.write_id);
        match db.coordinator_handoff_state() {
            HandoffState::Present(h) => {
                assert_eq!(h.write_id, global.write_id);
                assert_eq!(h.body, "- main fact");
            }
            other => panic!("global handoff must stay Present, got {other:?}"),
        }
        match db.coordinator_handoff_state_for_instance("device:phone") {
            HandoffState::Present(h) => assert_eq!(h.write_id, secondary.write_id),
            other => panic!("instance handoff must be Present, got {other:?}"),
        }
        let chosen =
            |instance: &str, replaced: &str| match db.coordinator_successor_handoff(instance, Some(replaced)).state {
                HandoffState::Present(h) => h.write_id,
                other => panic!("expected a handoff, got {other:?}"),
            };
        assert_eq!(chosen("device:phone", "token-phone"), secondary.write_id);
        // A later session never reads an older session's idle-reap note.
        assert_eq!(chosen("device:phone", "token-later"), global.write_id);
        assert_eq!(chosen("device:other", "token-phone"), global.write_id);
        assert_eq!(
            chosen(crate::MAIN_COORDINATOR_INSTANCE_ID, "token-main"),
            global.write_id
        );
    }
}
