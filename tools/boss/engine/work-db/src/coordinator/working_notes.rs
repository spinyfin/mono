//! Per-instance coordinator working notes (`coordinator_working_notes`).
//!
//! Each coordinator instance (`main`, `device:<id>`, and any later client kind)
//! keeps its own scratch notes here. They never enter shared facts and go only
//! to that instance's own replacement. The one exception is a revoked phone,
//! whose notes are marked `orphaned_for_main_at` and handed to `main` once.
//!
//! The metadata records that held these notes before the table
//! (`coordinator.working_notes.main` and `coordinator.instance.<id>.handoff`)
//! are kept as a mirror. Anything written to them by an older engine, or while
//! `coordinator_structured_handoff` is off, is imported the next time the
//! instance's notes are touched.

use anyhow::{Context, Result, bail};
use boss_engine_storage_values::{CoordinatorHandoff, HandoffState};
use boss_protocol::{DEVICE_INSTANCE_PREFIX, MAIN_COORDINATOR_INSTANCE_ID};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::coordinator_handoff_store::private_reset_notes_metadata_key;
use super::coordinator_tmux::instance_metadata_key;
use super::shared_facts::{delete_meta, get_meta, set_meta};
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261228_1830_coordinator_working_notes";

/// Cap on a `boss handoff notes write` body. The older `boss handoff write`
/// keeps its own, larger cap so a session started before this command existed
/// is never truncated.
pub const MAX_WORKING_NOTES_BYTES: usize = 4096;

/// How long an unrevoked phone's notes survive without a live session.
pub const DEVICE_WORKING_NOTES_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

/// Marker value recording that the mirror record was removed on purpose.
const MIRROR_EMPTY: &str = "empty";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_working_notes (
            instance_id           TEXT PRIMARY KEY,
            body                  TEXT NOT NULL,
            explicitly_empty      INTEGER NOT NULL DEFAULT 0,
            write_id              TEXT NOT NULL,
            writer_spawn_token    TEXT NOT NULL,
            written_at            INTEGER NOT NULL,
            orphaned_for_main_at  INTEGER,
            orphaned_device_label TEXT
        );",
    )
    .context("creating coordinator_working_notes")?;
    Ok(())
}

/// Reject a `boss handoff notes write` body that is blank or over the cap.
pub fn validate_working_notes_body(body: &str) -> Result<()> {
    if body.trim().is_empty() {
        bail!("working notes are blank; pass --none to record that there is nothing to carry over");
    }
    if body.len() > MAX_WORKING_NOTES_BYTES {
        bail!(
            "working notes are {} bytes; the cap is {MAX_WORKING_NOTES_BYTES} bytes",
            body.len()
        );
    }
    Ok(())
}

/// A revoked phone's notes waiting to be handed to `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedWorkingNotes {
    pub instance_id: String,
    pub device_label: Option<String>,
    pub write_id: String,
    pub body: String,
    pub written_at: i64,
}

impl OrphanedWorkingNotes {
    /// What `delete_delivered_orphaned_notes` needs to retire exactly this write.
    pub fn delivery_key(&self) -> (String, String) {
        (self.instance_id.clone(), self.write_id.clone())
    }
}

/// What revoking a paired device did with its working notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokedNotesOutcome {
    MarkedForMain,
    Deleted,
    AlreadyMarked,
}

fn mirror_marker_key(instance_id: &str) -> String {
    instance_metadata_key(instance_id, "last_v2_mirror_write_id")
}

fn upsert_in_tx(tx: &Transaction<'_>, instance_id: &str, note: &CoordinatorHandoff) -> Result<()> {
    tx.execute(
        "INSERT INTO coordinator_working_notes
             (instance_id, body, explicitly_empty, write_id, writer_spawn_token, written_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(instance_id) DO UPDATE SET
             body = excluded.body,
             explicitly_empty = excluded.explicitly_empty,
             write_id = excluded.write_id,
             writer_spawn_token = excluded.writer_spawn_token,
             written_at = excluded.written_at,
             orphaned_for_main_at = NULL,
             orphaned_device_label = NULL",
        params![
            instance_id,
            note.body,
            note.body.is_empty(),
            note.write_id,
            note.writer_spawn_token,
            note.written_at,
        ],
    )
    .context("persisting coordinator working notes")?;
    Ok(())
}

/// Delete an instance's row unless it is already waiting for `main`.
fn delete_own_row_in_tx(tx: &Transaction<'_>, instance_id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM coordinator_working_notes WHERE instance_id = ?1 AND orphaned_for_main_at IS NULL",
        [instance_id],
    )?;
    Ok(())
}

fn delete_mirror_in_tx(tx: &Transaction<'_>, instance_id: &str) -> Result<()> {
    delete_meta(tx, &private_reset_notes_metadata_key(instance_id))?;
    delete_meta(tx, &mirror_marker_key(instance_id))
}

/// Bring the table up to date with the mirror record. Returns why the record
/// could not be read, when it could not.
fn import_mirror_in_tx(tx: &Transaction<'_>, instance_id: &str) -> Result<Option<String>> {
    let marker_key = mirror_marker_key(instance_id);
    let marker = get_meta(tx, &marker_key)?;
    let Some(raw) = get_meta(tx, &private_reset_notes_metadata_key(instance_id))? else {
        // A record this table mirrored has since been removed by a flag-off
        // write that superseded it.
        if marker.is_some_and(|marker| marker != MIRROR_EMPTY) {
            delete_own_row_in_tx(tx, instance_id)?;
            delete_meta(tx, &marker_key)?;
        }
        return Ok(None);
    };
    let note = match serde_json::from_str::<CoordinatorHandoff>(&raw) {
        Ok(note) => note,
        Err(error) => {
            return Ok(Some(format!(
                "stored coordinator working notes are not valid JSON: {error}"
            )));
        }
    };
    if marker.as_deref() != Some(note.write_id.as_str()) {
        upsert_in_tx(tx, instance_id, &note)?;
        set_meta(tx, &marker_key, &note.write_id)?;
    }
    Ok(None)
}

/// One instance's own notes. A row waiting for `main` is no longer its own.
pub(crate) fn working_notes_state_in_tx(tx: &Transaction<'_>, instance_id: &str) -> Result<HandoffState> {
    if let Some(error) = import_mirror_in_tx(tx, instance_id)? {
        return Ok(HandoffState::Unreadable(error));
    }
    let note = tx
        .query_row(
            "SELECT body, write_id, writer_spawn_token, written_at FROM coordinator_working_notes
             WHERE instance_id = ?1 AND orphaned_for_main_at IS NULL",
            [instance_id],
            |row| {
                Ok(CoordinatorHandoff {
                    body: row.get(0)?,
                    write_id: row.get(1)?,
                    writer_spawn_token: row.get(2)?,
                    written_at: row.get(3)?,
                    writer_instance_id: instance_id.to_owned(),
                })
            },
        )
        .optional()?;
    Ok(note.map_or(HandoffState::Missing, HandoffState::Present))
}

/// Store `note` as its writer's working notes and mirror it. An empty body is
/// the explicit "nothing to carry over", mirrored as no record at all.
pub(crate) fn write_working_notes_in_tx(tx: &Transaction<'_>, note: &CoordinatorHandoff) -> Result<()> {
    let instance_id = note.writer_instance_id.as_str();
    upsert_in_tx(tx, instance_id, note)?;
    let key = private_reset_notes_metadata_key(instance_id);
    let marker_key = mirror_marker_key(instance_id);
    if note.body.is_empty() {
        delete_meta(tx, &key)?;
        set_meta(tx, &marker_key, MIRROR_EMPTY)
    } else {
        set_meta(
            tx,
            &key,
            &serde_json::to_string(note).context("encoding coordinator working notes")?,
        )?;
        set_meta(tx, &marker_key, &note.write_id)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Deal with a revoked phone's notes. With structured handoff on, notes
    /// with something in them (or a summary of interrupted work) are kept for
    /// `main`; otherwise they are deleted. With it off, rows already waiting
    /// for `main` are left alone.
    pub fn hand_over_revoked_device_notes(
        &self,
        instance_id: &str,
        interrupted_summary: Option<&str>,
        structured_handoff_enabled: bool,
        now_epoch_secs: i64,
    ) -> Result<RevokedNotesOutcome> {
        let Some(device_id) = instance_id.strip_prefix(DEVICE_INSTANCE_PREFIX) else {
            bail!("only a paired device's working notes can be handed over, not {instance_id}");
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let marked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_working_notes
             WHERE instance_id = ?1 AND orphaned_for_main_at IS NOT NULL)",
            [instance_id],
            |row| row.get(0),
        )?;
        let outcome = if marked {
            RevokedNotesOutcome::AlreadyMarked
        } else if !structured_handoff_enabled {
            delete_own_row_in_tx(&tx, instance_id)?;
            RevokedNotesOutcome::Deleted
        } else {
            let existing = match working_notes_state_in_tx(&tx, instance_id)? {
                HandoffState::Present(note) => Some(note),
                HandoffState::Missing | HandoffState::Unreadable(_) => None,
            };
            let body = [existing.as_ref().map(|note| note.body.as_str()), interrupted_summary]
                .into_iter()
                .flatten()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if body.is_empty() {
                delete_own_row_in_tx(&tx, instance_id)?;
                RevokedNotesOutcome::Deleted
            } else {
                let note = match existing {
                    Some(note) => CoordinatorHandoff { body, ..note },
                    None => CoordinatorHandoff {
                        write_id: (self.token_generator)(),
                        body,
                        written_at: now_epoch_secs,
                        writer_spawn_token: String::new(),
                        writer_instance_id: instance_id.to_owned(),
                    },
                };
                upsert_in_tx(&tx, instance_id, &note)?;
                let label: Option<String> = tx
                    .query_row(
                        "SELECT device_name FROM paired_clients WHERE device_id = ?1",
                        [device_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                tx.execute(
                    "UPDATE coordinator_working_notes
                     SET orphaned_for_main_at = ?2, orphaned_device_label = ?3 WHERE instance_id = ?1",
                    params![instance_id, now_epoch_secs, label],
                )?;
                RevokedNotesOutcome::MarkedForMain
            }
        };
        delete_mirror_in_tx(&tx, instance_id)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Revoked phones' notes `main` has not been handed yet, oldest first.
    pub fn pending_orphaned_working_notes(&self) -> Result<Vec<OrphanedWorkingNotes>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT instance_id, orphaned_device_label, write_id, body, written_at
             FROM coordinator_working_notes WHERE orphaned_for_main_at IS NOT NULL
             ORDER BY orphaned_for_main_at, instance_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(OrphanedWorkingNotes {
                instance_id: row.get(0)?,
                device_label: row.get(1)?,
                write_id: row.get(2)?,
                body: row.get(3)?,
                written_at: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Drop handed-over notes once `main` has received them.
    pub fn delete_delivered_orphaned_notes(&self, delivered: &[(String, String)]) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (instance_id, write_id) in delivered {
            tx.execute(
                "DELETE FROM coordinator_working_notes
                 WHERE instance_id = ?1 AND write_id = ?2 AND orphaned_for_main_at IS NOT NULL",
                params![instance_id, write_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete notes of unrevoked phones that have been silent past the
    /// retention period and have no live session. Returns how many went.
    pub fn purge_stale_device_working_notes(&self, live_instance_ids: &[String], now_epoch_secs: i64) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Import first, so notes only the mirror holds age from their own write.
        let prefix = format!("coordinator.instance.{DEVICE_INSTANCE_PREFIX}");
        let mirrored: Vec<String> = tx
            .prepare("SELECT key FROM metadata WHERE key LIKE ?1")?
            .query_map([format!("{prefix}%.handoff")], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for key in mirrored {
            if let Some(instance_id) = key
                .strip_prefix("coordinator.instance.")
                .and_then(|rest| rest.strip_suffix(".handoff"))
            {
                import_mirror_in_tx(&tx, instance_id)?;
            }
        }
        let stale: Vec<String> = tx
            .prepare(
                "SELECT instance_id FROM coordinator_working_notes
                 WHERE orphaned_for_main_at IS NULL AND instance_id LIKE ?1 AND written_at < ?2",
            )?
            .query_map(
                params![
                    format!("{DEVICE_INSTANCE_PREFIX}%"),
                    now_epoch_secs - DEVICE_WORKING_NOTES_RETENTION_SECS
                ],
                |row| row.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let mut purged = 0;
        for instance_id in stale {
            if instance_id == MAIN_COORDINATOR_INSTANCE_ID || live_instance_ids.contains(&instance_id) {
                continue;
            }
            delete_own_row_in_tx(&tx, &instance_id)?;
            delete_mirror_in_tx(&tx, &instance_id)?;
            purged += 1;
        }
        tx.commit()?;
        Ok(purged)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::test_support::open_with_cached_schema;

    const PHONE: &str = "device:phone";

    fn db() -> WorkDb {
        open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    fn set_raw(db: &WorkDb, instance_id: &str, write_id: &str, body: &str, written_at: i64) {
        let note = CoordinatorHandoff {
            write_id: write_id.to_owned(),
            body: body.to_owned(),
            written_at,
            writer_spawn_token: "old".to_owned(),
            writer_instance_id: instance_id.to_owned(),
        };
        db.set_metadata(
            &private_reset_notes_metadata_key(instance_id),
            &serde_json::to_string(&note).unwrap(),
        )
        .unwrap();
    }

    fn body(db: &WorkDb, instance_id: &str) -> Option<String> {
        match db.coordinator_reset_notes_state(instance_id) {
            HandoffState::Present(note) => Some(note.body),
            HandoffState::Missing => None,
            HandoffState::Unreadable(error) => panic!("{error}"),
        }
    }

    fn mirrored_body(db: &WorkDb, instance_id: &str) -> Option<String> {
        db.get_metadata(&private_reset_notes_metadata_key(instance_id))
            .unwrap()
            .map(|raw| serde_json::from_str::<CoordinatorHandoff>(&raw).unwrap().body)
    }

    #[test]
    fn imports_v1_records_losslessly_and_keeps_instances_apart() {
        let db = db();
        let long = "n".repeat(12 * 1024);
        set_raw(&db, PHONE, "w-phone", &long, 10);
        set_raw(&db, MAIN_COORDINATOR_INSTANCE_ID, "w-main", "main notes", 11);

        assert_eq!(body(&db, PHONE), Some(long));
        assert_eq!(body(&db, MAIN_COORDINATOR_INSTANCE_ID).as_deref(), Some("main notes"));
        assert_eq!(body(&db, "device:other"), None);
    }

    #[test]
    fn writes_are_mirrored_for_a_flag_off_reader() {
        let db = db();
        db.set_coordinator_reset_notes("phone notes", "spawn", PHONE, 10)
            .unwrap();
        assert_eq!(mirrored_body(&db, PHONE).as_deref(), Some("phone notes"));

        db.set_coordinator_reset_notes("", "spawn", PHONE, 11).unwrap();
        assert_eq!(mirrored_body(&db, PHONE), None);
        assert_eq!(body(&db, PHONE).as_deref(), Some(""));
    }

    #[test]
    fn a_flag_off_write_replaces_the_row_when_the_flag_returns() {
        let db = db();
        for before in ["before", ""] {
            db.set_coordinator_reset_notes(before, "spawn", PHONE, 10).unwrap();
            set_raw(&db, PHONE, &format!("off-{before}"), "written while off", 20);
            assert_eq!(body(&db, PHONE).as_deref(), Some("written while off"));
        }
    }

    #[test]
    fn a_record_removed_while_off_takes_the_row_with_it() {
        let db = db();
        db.set_coordinator_reset_notes("superseded", "spawn", PHONE, 10)
            .unwrap();
        db.delete_metadata(&private_reset_notes_metadata_key(PHONE)).unwrap();
        assert_eq!(body(&db, PHONE), None);
    }

    #[test]
    fn revoking_with_the_flag_on_hands_notes_to_main_once() {
        let db = db();
        db.set_coordinator_reset_notes("phone notes", "spawn", PHONE, 10)
            .unwrap();
        let outcome = db
            .hand_over_revoked_device_notes(PHONE, Some("A turn was interrupted."), true, 20)
            .unwrap();
        assert_eq!(outcome, RevokedNotesOutcome::MarkedForMain);
        // A repeated teardown changes nothing.
        assert_eq!(
            db.hand_over_revoked_device_notes(PHONE, None, true, 30).unwrap(),
            RevokedNotesOutcome::AlreadyMarked
        );
        assert_eq!(body(&db, PHONE), None);
        assert_eq!(mirrored_body(&db, PHONE), None);

        let pending = db.pending_orphaned_working_notes().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, "phone notes\n\nA turn was interrupted.");
        db.delete_delivered_orphaned_notes(&pending.iter().map(|n| n.delivery_key()).collect::<Vec<_>>())
            .unwrap();
        assert!(db.pending_orphaned_working_notes().unwrap().is_empty());
    }

    #[test]
    fn revoking_deletes_empty_notes_and_everything_while_off() {
        let db = db();
        db.set_coordinator_reset_notes("", "spawn", PHONE, 10).unwrap();
        assert_eq!(
            db.hand_over_revoked_device_notes(PHONE, None, true, 20).unwrap(),
            RevokedNotesOutcome::Deleted
        );
        db.set_coordinator_reset_notes("phone notes", "spawn", PHONE, 30)
            .unwrap();
        assert_eq!(
            db.hand_over_revoked_device_notes(PHONE, Some("interrupted"), false, 40)
                .unwrap(),
            RevokedNotesOutcome::Deleted
        );
        assert_eq!(body(&db, PHONE), None);
        assert!(db.pending_orphaned_working_notes().unwrap().is_empty());
    }

    #[test]
    fn purge_takes_only_silent_unrevoked_phones() {
        let db = db();
        let now = DEVICE_WORKING_NOTES_RETENTION_SECS + 100;
        db.set_coordinator_reset_notes("main", "spawn", MAIN_COORDINATOR_INSTANCE_ID, 1)
            .unwrap();
        db.set_coordinator_reset_notes("stale", "spawn", "device:stale", 1)
            .unwrap();
        db.set_coordinator_reset_notes("live", "spawn", "device:live", 1)
            .unwrap();
        db.set_coordinator_reset_notes("fresh", "spawn", "device:fresh", now)
            .unwrap();
        db.set_coordinator_reset_notes("revoked", "spawn", "device:revoked", 1)
            .unwrap();
        db.hand_over_revoked_device_notes("device:revoked", None, true, 2)
            .unwrap();
        set_raw(&db, "device:unimported", "w", "only mirrored", 1);

        let purged = db
            .purge_stale_device_working_notes(&["device:live".to_owned()], now)
            .unwrap();

        assert_eq!(purged, 2);
        assert_eq!(body(&db, "device:stale"), None);
        assert_eq!(body(&db, "device:unimported"), None);
        assert!(body(&db, MAIN_COORDINATOR_INSTANCE_ID).is_some());
        assert!(body(&db, "device:live").is_some());
        assert!(body(&db, "device:fresh").is_some());
        assert_eq!(db.pending_orphaned_working_notes().unwrap().len(), 1);
    }
}
