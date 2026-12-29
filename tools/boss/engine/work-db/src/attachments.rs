//! `work_attachments` accessors — the metadata ledger for screenshot evidence
//! kept for a worker's own verification and for an operator inspecting a run
//! locally.
//!
//! Bytes live outside this table, content-addressed under the engine state
//! root (`boss_engine_attachments::store`). What is stored here is everything
//! an operator or a retention pass needs *about* an image: who produced it,
//! for which work item, when, how big, and whether retention has since taken
//! the bytes back.
//!
//! Shaped after [`crate::proposals`], the sibling worker-ingress ledger:
//! replay lookup, cap counting, and insert inside one `Immediate`
//! transaction, so two concurrent `boss attach` calls from one run cannot both
//! observe "under the cap" and both insert.
//!
//! Design: `tools/boss/docs/designs/worker-screenshot-evidence-attachments.md`.

use super::*;
use boss_engine_attachments::{IngestedImage, RetainedAttachment};
use boss_protocol::{
    ATTACHMENT_CAP_PER_EXECUTION, ATTACHMENT_CAP_PER_WORK_ITEM, AttachmentMediaType, ProposalErrorCode,
    ProposalSubmissionError, WorkAttachment,
};

/// One `SubmitAttachment` write, after the handler has attributed the caller
/// and the store has validated and durably written the bytes.
///
/// Deliberately not constructible from worker-supplied strings alone:
/// `execution_id` comes from the socket peer and `image` from the store's
/// own inspection of the file.
pub struct SubmitAttachmentInput<'a> {
    /// The execution the socket peer resolved to.
    pub execution_id: &'a str,
    /// The execution's work item, denormalised so the reviewer-facing listing
    /// needs no join.
    pub work_item_id: &'a str,
    pub image: &'a IngestedImage,
    /// Worker-supplied description; empty when none was given.
    pub caption: &'a str,
}

/// Migration id replacing `UNIQUE (execution_id, content_digest)` with
/// `UNIQUE (execution_id, content_digest, caption)` on `work_attachments`.
pub(crate) const REPLAY_KEY_MIGRATION_ID: &str = "20261223_1412_work_attachments_caption_replay_key";

const OLD_REPLAY_UNIQUE: &str = "UNIQUE (execution_id, content_digest)";
const NEW_REPLAY_UNIQUE: &str = "UNIQUE (execution_id, content_digest, caption)";

/// Rebuild `work_attachments` so its unique replay key includes `caption`,
/// while preserving every existing row, index, and trigger attached to the
/// table.
pub(crate) fn migrate_caption_replay_key(conn: &Connection) -> Result<()> {
    let schema: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'work_attachments'",
        [],
        |row| row.get(0),
    )?;
    if schema.contains(NEW_REPLAY_UNIQUE) {
        return Ok(());
    }
    anyhow::ensure!(
        schema.contains(OLD_REPLAY_UNIQUE),
        "work_attachments unique constraint is not the expected clause: {schema}"
    );

    let indexes = conn
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'work_attachments' AND sql IS NOT NULL",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let triggers = conn
        .prepare("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'work_attachments' AND sql IS NOT NULL")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    // SQLite stores the table name quoted once it has been through
    // `ALTER TABLE ... RENAME`, so accept both spellings.
    let renamed = ["CREATE TABLE work_attachments", "CREATE TABLE \"work_attachments\""]
        .iter()
        .find_map(|head| {
            schema
                .starts_with(head)
                .then(|| schema.replacen(head, "CREATE TABLE work_attachments_new", 1))
        })
        .ok_or_else(|| anyhow::anyhow!("work_attachments has an unexpected CREATE statement: {schema}"))?;
    let new_schema = renamed.replacen(OLD_REPLAY_UNIQUE, NEW_REPLAY_UNIQUE, 1);

    conn.execute_batch(&new_schema)?;
    conn.execute_batch(
        "INSERT INTO work_attachments_new SELECT * FROM work_attachments;
         DROP TABLE work_attachments;
         ALTER TABLE work_attachments_new RENAME TO work_attachments;",
    )?;
    for index in indexes {
        conn.execute_batch(&index)?;
    }
    for trigger in triggers {
        conn.execute_batch(&trigger)?;
    }
    Ok(())
}

/// What [`WorkDb::submit_work_attachment`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitAttachmentOutcome {
    pub attachment: WorkAttachment,
    /// `true` when this execution had already stored these exact bytes under
    /// the same caption and the call returned the existing row untouched. A
    /// success either way.
    pub already_stored: bool,
}

const SELECT_WORK_ATTACHMENT: &str = "SELECT id, execution_id, work_item_id, caption, content_digest,
            media_type, pixel_width, pixel_height, size_bytes, source_name,
            created_at, reclaimed_at
     FROM work_attachments";

/// Map a `work_attachments` row positionally from the `SELECT` above, per the
/// DB-mapper convention: adding a column without mapping it is a compile
/// error rather than a silent omission.
///
/// `media_type` is stored as TEXT with no `CHECK` (matching every sibling
/// table's enum-as-TEXT convention). An unparseable value is a corrupt row,
/// and failing the read is deliberate — coercing it to a default would mean
/// serving a JPEG with `Content-Type: image/png`.
fn map_work_attachment(row: &Row<'_>) -> rusqlite::Result<WorkAttachment> {
    let media_raw: String = row.get(5)?;
    let media_type = media_raw
        .parse::<AttachmentMediaType>()
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, err.into()))?;
    Ok(WorkAttachment {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        caption: row.get(3)?,
        content_digest: row.get(4)?,
        media_type,
        pixel_width: row.get::<_, i64>(6)?.max(0) as u32,
        pixel_height: row.get::<_, i64>(7)?.max(0) as u32,
        size_bytes: row.get::<_, i64>(8)?.max(0) as u64,
        source_name: row.get(9)?,
        created_at: row.get(10)?,
        reclaimed_at: row.get(11)?,
    })
}

fn find_by_replay_key(
    conn: &Connection,
    execution_id: &str,
    content_digest: &str,
    caption: &str,
) -> Result<Option<WorkAttachment>> {
    let sql = format!("{SELECT_WORK_ATTACHMENT} WHERE execution_id = ?1 AND content_digest = ?2 AND caption = ?3");
    conn.query_row(
        &sql,
        params![execution_id, content_digest, caption],
        map_work_attachment,
    )
    .optional()
    .map_err(Into::into)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Whether [`Self::submit_work_attachment`] would currently accept these
    /// bytes and caption: an exact replay, or a new attachment under both caps.
    ///
    /// Asked before the store writes any bytes, so a worker at its cap is
    /// refused without a blob ever landing on disk. The insert transaction
    /// re-checks; this is the cheap pre-flight, not the authority.
    pub fn preflight_work_attachment(
        &self,
        input: &SubmitAttachmentInput<'_>,
    ) -> Result<std::result::Result<(), ProposalSubmissionError>> {
        let conn = self.connect()?;
        Ok(admit_attachment(&conn, input)?.map(|_replay| ()))
    }

    /// Insert an attachment row, or return the existing one when this
    /// execution already stored these exact bytes under the same caption.
    ///
    /// Identical bytes submitted under a different caption get their own row
    /// while sharing the single content-addressed blob on disk.
    ///
    /// The replay and cap decision is [`admit_attachment`], made inside the
    /// same transaction as the insert.
    ///
    /// Returns `Err` for a storage failure and `Ok(Err(_))` for a cap
    /// refusal, which is a normal typed outcome the worker is meant to read.
    pub fn submit_work_attachment(
        &self,
        input: SubmitAttachmentInput<'_>,
    ) -> Result<std::result::Result<SubmitAttachmentOutcome, ProposalSubmissionError>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        match admit_attachment(&tx, &input)? {
            Ok(Some(existing)) => {
                return Ok(Ok(SubmitAttachmentOutcome {
                    attachment: existing,
                    already_stored: true,
                }));
            }
            Ok(None) => {}
            Err(refusal) => return Ok(Err(refusal)),
        }

        let id = next_id("atc");
        let now = now_string();
        tx.execute(
            "INSERT INTO work_attachments
                 (id, execution_id, work_item_id, caption, content_digest, media_type,
                  pixel_width, pixel_height, size_bytes, source_name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                input.execution_id,
                input.work_item_id,
                input.caption,
                input.image.content_digest,
                input.image.media_type.as_str(),
                input.image.pixel_width as i64,
                input.image.pixel_height as i64,
                input.image.size_bytes as i64,
                input.image.source_name,
                now,
            ],
        )?;
        tx.commit()?;

        Ok(Ok(SubmitAttachmentOutcome {
            attachment: WorkAttachment {
                id,
                execution_id: input.execution_id.to_owned(),
                work_item_id: input.work_item_id.to_owned(),
                caption: input.caption.to_owned(),
                content_digest: input.image.content_digest.clone(),
                media_type: input.image.media_type,
                pixel_width: input.image.pixel_width,
                pixel_height: input.image.pixel_height,
                size_bytes: input.image.size_bytes,
                source_name: input.image.source_name.clone(),
                created_at: now,
                reclaimed_at: None,
            },
            already_stored: false,
        }))
    }

    /// One attachment by id, including reclaimed tombstones — the evidence
    /// server needs the tombstone to explain a dead link rather than 404.
    pub fn get_work_attachment(&self, attachment_id: &str) -> Result<Option<WorkAttachment>> {
        let conn = self.connect()?;
        let sql = format!("{SELECT_WORK_ATTACHMENT} WHERE id = ?1");
        conn.query_row(&sql, params![attachment_id], map_work_attachment)
            .optional()
            .map_err(Into::into)
    }

    /// Every attachment for a work item, newest first, across all its
    /// executions. Scoped to the work item rather than one execution because
    /// a revision chain produces several runs against one PR and the
    /// reviewer-facing question is "what evidence exists for this PR".
    pub fn list_work_attachments_for_work_item(&self, work_item_id: &str) -> Result<Vec<WorkAttachment>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_WORK_ATTACHMENT}
             WHERE work_item_id = ?1
             ORDER BY created_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![work_item_id], map_work_attachment)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Every attachment across a chain root and every revision task in its
    /// chain, newest first. Mirrors [`WorkDb::list_executions_for_chain`]:
    /// a revision chain produces several runs against one PR, and the
    /// screenshot viewer's question is "what evidence exists for this
    /// chain", not "what did this one work item's own executions render" —
    /// `work_item_id` on each row (see the corrected doc comment on
    /// [`WorkAttachment::work_item_id`]) is the executing row's own id, so a
    /// revision's screenshots never surface under the chain root's id
    /// without this union.
    pub fn list_work_attachments_for_chain(&self, chain_root_id: &str) -> Result<Vec<WorkAttachment>> {
        let conn = self.connect()?;
        let revision_ids = collect_chain_revision_ids(&conn, chain_root_id)?;
        let mut all_ids = vec![chain_root_id.to_owned()];
        all_ids.extend(revision_ids);

        let placeholders = all_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "{SELECT_WORK_ATTACHMENT}
             WHERE work_item_id IN ({placeholders})
             ORDER BY created_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = all_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), map_work_attachment)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// The attachments the phone shows for a revision family, newest first.
    /// Unlike [`WorkDb::list_work_attachments_for_chain`], this leaves out
    /// archived revisions: they have no R-number, so their screenshots would
    /// otherwise read as the original's.
    pub fn list_work_attachments_for_live_family(&self, chain_root_id: &str) -> Result<Vec<WorkAttachment>> {
        let conn = self.connect()?;
        let sql = format!(
            "{LIVE_FAMILY_CTE}
             {SELECT_WORK_ATTACHMENT}
             WHERE work_item_id IN (SELECT id FROM family)
             ORDER BY created_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![chain_root_id], map_work_attachment)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Whether [`WorkDb::list_work_attachments_for_live_family`] would return
    /// any row, without loading them. Reclaimed tombstones count: the phone
    /// still shows them as removed evidence, so the section must stay visible.
    pub fn has_work_attachments_for_live_family(&self, chain_root_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let sql = format!(
            "{LIVE_FAMILY_CTE}
             SELECT EXISTS(
                 SELECT 1 FROM work_attachments
                  WHERE work_item_id IN (SELECT id FROM family)
             )"
        );
        Ok(conn.query_row(&sql, params![chain_root_id], |row| row.get(0))?)
    }

    /// Every attachment in the install, newest first. Backs
    /// `bossctl attachments list`, which reads `state.db` directly and must
    /// work when the engine is wedged.
    pub fn list_all_work_attachments(&self) -> Result<Vec<WorkAttachment>> {
        let conn = self.connect()?;
        let sql = format!("{SELECT_WORK_ATTACHMENT} ORDER BY created_at DESC, id DESC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_work_attachment)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Retention candidates: every not-yet-reclaimed attachment, with the
    /// liveness of its owning execution attached.
    ///
    /// Liveness comes from the execution's *status*, never from file mtime —
    /// the same rule the Codex/Grok home sweeps follow.
    pub fn list_retained_attachments(&self) -> Result<Vec<RetainedAttachment>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT a.id, a.content_digest, a.media_type, a.size_bytes, a.created_at, e.status
             FROM work_attachments a
             LEFT JOIN work_executions e ON e.id = a.execution_id
             WHERE a.reclaimed_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            let media_raw: String = row.get(2)?;
            let media_type = media_raw
                .parse::<AttachmentMediaType>()
                .map_err(|err| rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, err.into()))?;
            let created_at: String = row.get(4)?;
            let status: Option<String> = row.get(5)?;
            Ok(RetainedAttachment {
                id: row.get(0)?,
                content_digest: row.get(1)?,
                media_type,
                // A row whose execution is missing (pruned out from under it)
                // is not live: nothing is going to link it again.
                is_live: status
                    .and_then(|s| s.parse::<boss_protocol::ExecutionStatus>().ok())
                    .is_some_and(|s| !s.is_terminal()),
                age_anchor_epoch: created_at.parse::<i64>().unwrap_or(0),
                size_bytes: row.get::<_, i64>(3)?.max(0) as u64,
            })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Every content digest still referenced by a live (non-reclaimed) row.
    /// The orphan sweep uses this to tell "a blob whose rows are all gone"
    /// from "a blob a row still points at".
    pub fn referenced_attachment_digests(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT DISTINCT content_digest FROM work_attachments WHERE reclaimed_at IS NULL")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Stamp `reclaimed_at` on rows whose bytes retention has taken back.
    /// The rows survive on purpose — see the migration's doc comment.
    pub fn mark_attachments_reclaimed(&self, attachment_ids: &[String]) -> Result<usize> {
        if attachment_ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.connect()?;
        let now = now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut updated = 0usize;
        {
            let mut stmt =
                tx.prepare("UPDATE work_attachments SET reclaimed_at = ?2 WHERE id = ?1 AND reclaimed_at IS NULL")?;
            for id in attachment_ids {
                updated += stmt.execute(params![id, now])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }
}

/// Decide one submission: `Ok(Some(row))` for an exact replay, `Ok(None)` for a
/// new attachment under both caps, `Err` for a cap refusal.
///
/// The replay lookup comes first, mirroring `submit_worker_proposal`: an exact
/// resubmission is not charged against the caps, because a worker whose
/// connection dropped mid-reply must be able to retry work it already did. A
/// new caption counts as a new attachment.
fn admit_attachment(
    conn: &Connection,
    input: &SubmitAttachmentInput<'_>,
) -> Result<std::result::Result<Option<WorkAttachment>, ProposalSubmissionError>> {
    if let Some(existing) = find_by_replay_key(conn, input.execution_id, &input.image.content_digest, input.caption)? {
        return Ok(Ok(Some(existing)));
    }
    let (for_execution, for_work_item) = count_attachments(conn, input.execution_id, input.work_item_id)?;
    Ok(check_attachment_caps(for_execution, for_work_item).map(|()| None))
}

/// Count live attachments this run and this work item have already stored.
///
/// Reclaimed tombstones are excluded: the caps are runaway-loop protection
/// against bytes landing on disk, not a lifetime ledger.
fn count_attachments(conn: &Connection, execution_id: &str, work_item_id: &str) -> Result<(usize, usize)> {
    let for_execution: i64 = conn.query_row(
        "SELECT COUNT(*) FROM work_attachments
         WHERE execution_id = ?1 AND reclaimed_at IS NULL",
        params![execution_id],
        |row| row.get(0),
    )?;
    let for_work_item: i64 = conn.query_row(
        "SELECT COUNT(*) FROM work_attachments
         WHERE work_item_id = ?1 AND reclaimed_at IS NULL",
        params![work_item_id],
        |row| row.get(0),
    )?;
    Ok((for_execution.max(0) as usize, for_work_item.max(0) as usize))
}

/// Refuse once either cap is reached. Caps are runaway-loop protection, not
/// scarcity — a run that legitimately needs two dozen renders is already an
/// unusually visual PR — so the message says what is going on rather than
/// inviting a retry that cannot succeed.
fn check_attachment_caps(
    for_execution: usize,
    for_work_item: usize,
) -> std::result::Result<(), ProposalSubmissionError> {
    if for_execution >= ATTACHMENT_CAP_PER_EXECUTION {
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::RateLimited,
            format!(
                "this run has already stored {for_execution} attachments (cap \
                 {ATTACHMENT_CAP_PER_EXECUTION}). The cap is runaway-loop protection; if you \
                 genuinely need more evidence than this, say so in the PR body instead."
            ),
        ));
    }
    if for_work_item >= ATTACHMENT_CAP_PER_WORK_ITEM {
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::RateLimited,
            format!(
                "this work item has accumulated {for_work_item} attachments across its executions \
                 (cap {ATTACHMENT_CAP_PER_WORK_ITEM})."
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use boss_engine_attachments::IngestedImage;

    fn image(digest: &str) -> IngestedImage {
        IngestedImage {
            content_digest: digest.to_owned(),
            media_type: AttachmentMediaType::Png,
            pixel_width: 800,
            pixel_height: 600,
            size_bytes: 4096,
            source_name: "shot.png".to_owned(),
        }
    }

    fn seed(db: &WorkDb) -> (String, String) {
        let product = create_test_product(db);
        let chore = create_test_chore(db, &product.id, "attachment-chore");
        let execution = create_ready_chore_execution(db, &chore.id);
        (execution.id, chore.id)
    }

    #[test]
    fn stores_and_lists_newest_first() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        for digest in ["aa", "bb"] {
            db.submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image(digest),
                caption: "after the fix",
            })
            .unwrap()
            .unwrap();
        }

        let listed = db.list_work_attachments_for_work_item(&work_item_id).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].caption, "after the fix");
        assert!(listed.iter().all(|a| a.reclaimed_at.is_none()));
        assert!(listed.iter().all(|a| a.id.starts_with("atc_")));
    }

    #[test]
    fn family_attachment_existence_counts_tombstones_without_loading_rows() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);
        assert!(!db.has_work_attachments_for_live_family(&work_item_id).unwrap());

        let stored = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("existence"),
                caption: "evidence",
            })
            .unwrap()
            .unwrap();
        assert!(db.has_work_attachments_for_live_family(&work_item_id).unwrap());

        db.mark_attachments_reclaimed(std::slice::from_ref(&stored.attachment.id))
            .unwrap();
        assert!(
            db.has_work_attachments_for_live_family(&work_item_id).unwrap(),
            "a reclaimed screenshot is still listable evidence"
        );
    }

    #[test]
    fn resubmitting_identical_bytes_and_caption_is_a_replay_not_a_duplicate() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        let first = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("same"),
                caption: "one",
            })
            .unwrap()
            .unwrap();
        let second = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("same"),
                caption: "one",
            })
            .unwrap()
            .unwrap();

        assert!(!first.already_stored);
        assert!(second.already_stored);
        assert_eq!(first.attachment.id, second.attachment.id);
        assert_eq!(db.list_work_attachments_for_work_item(&work_item_id).unwrap().len(), 1);
    }

    #[test]
    fn same_image_with_different_captions_stores_distinct_rows() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        let before = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("same"),
                caption: "Before: 3 threads",
            })
            .unwrap()
            .unwrap();
        let after = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("same"),
                caption: "After: 6 threads",
            })
            .unwrap()
            .unwrap();

        assert!(!before.already_stored);
        assert!(!after.already_stored);
        assert_ne!(before.attachment.id, after.attachment.id);
        assert_eq!(before.attachment.content_digest, after.attachment.content_digest);

        let for_item: Vec<String> = db
            .list_work_attachments_for_work_item(&work_item_id)
            .unwrap()
            .into_iter()
            .map(|a| a.caption)
            .collect();
        assert_eq!(for_item.len(), 2);
        assert!(for_item.contains(&"Before: 3 threads".to_owned()));
        assert!(for_item.contains(&"After: 6 threads".to_owned()));

        let for_chain: Vec<String> = db
            .list_work_attachments_for_chain(&work_item_id)
            .unwrap()
            .into_iter()
            .map(|a| a.caption)
            .collect();
        assert_eq!(for_chain.len(), 2);
        assert!(for_chain.contains(&"Before: 3 threads".to_owned()));
        assert!(for_chain.contains(&"After: 6 threads".to_owned()));
    }

    #[test]
    fn reclaiming_one_of_two_captions_keeps_the_shared_blob_referenced() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        let before = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("shared"),
                caption: "Before: view",
            })
            .unwrap()
            .unwrap();
        let after = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("shared"),
                caption: "After: view",
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            db.mark_attachments_reclaimed(std::slice::from_ref(&before.attachment.id))
                .unwrap(),
            1
        );
        assert!(
            db.referenced_attachment_digests().unwrap().contains("shared"),
            "the surviving caption row still references the shared blob"
        );
        assert_eq!(
            db.mark_attachments_reclaimed(std::slice::from_ref(&after.attachment.id))
                .unwrap(),
            1
        );
        assert!(
            db.referenced_attachment_digests().unwrap().is_empty(),
            "once every row sharing the blob is reclaimed, the digest is no longer referenced"
        );
    }

    #[test]
    fn exact_replay_is_not_charged_against_caps_but_new_caption_is() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        for n in 0..ATTACHMENT_CAP_PER_EXECUTION {
            db.submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image(&format!("digest-{n}")),
                caption: "original",
            })
            .unwrap()
            .unwrap();
        }

        let replay = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("digest-0"),
                caption: "original",
            })
            .unwrap()
            .expect("an exact replay must not be charged against the cap");
        assert!(replay.already_stored);

        let refusal = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("digest-0"),
                caption: "new caption",
            })
            .unwrap()
            .expect_err("a new caption counts as a new attachment and must hit the cap");
        assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
    }

    #[test]
    fn caption_replay_key_migration_preserves_rows_indexes_and_triggers() {
        let (dir, db) = open_db();
        let path = db.path().to_path_buf();
        let (execution_id, work_item_id) = seed(&db);
        let index_definitions = |conn: &Connection| -> Vec<String> {
            conn.prepare(
                "SELECT sql FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'work_attachments' AND sql IS NOT NULL
                 ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        let indexes_before;
        {
            let conn = db.connect().unwrap();
            indexes_before = index_definitions(&conn);
            let triggers: Vec<String> = conn
                .prepare("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'work_attachments' AND sql IS NOT NULL")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(!indexes_before.is_empty());
            assert!(!triggers.is_empty());

            // Recreate the pre-migration table shape with existing rows.
            conn.execute_batch(&format!(
                "DROP TABLE work_attachments;
                 CREATE TABLE work_attachments (
                     id             TEXT PRIMARY KEY,
                     execution_id   TEXT NOT NULL,
                     work_item_id   TEXT NOT NULL,
                     caption        TEXT NOT NULL DEFAULT '',
                     content_digest TEXT NOT NULL,
                     media_type     TEXT NOT NULL,
                     pixel_width    INTEGER NOT NULL,
                     pixel_height   INTEGER NOT NULL,
                     size_bytes     INTEGER NOT NULL,
                     source_name    TEXT NOT NULL,
                     created_at     TEXT NOT NULL,
                     reclaimed_at   TEXT,
                     UNIQUE (execution_id, content_digest)
                 );
                 INSERT INTO work_attachments
                     (id, execution_id, work_item_id, caption, content_digest, media_type,
                      pixel_width, pixel_height, size_bytes, source_name, created_at)
                 VALUES
                     ('atc_existing_1', '{execution_id}', '{work_item_id}', 'Before: 3 threads', 'digest_a', 'png', 800, 600, 4096, 'before.png', '1700000001'),
                     ('atc_existing_2', '{execution_id}', '{work_item_id}', 'Other view', 'digest_b', 'png', 640, 480, 2048, 'other.png', '1700000002');
                 DELETE FROM schema_migrations WHERE id = '{REPLAY_KEY_MIGRATION_ID}';"
            ))
            .unwrap();
            for sql in &indexes_before {
                conn.execute_batch(sql).unwrap();
            }
            for sql in triggers {
                conn.execute_batch(&sql).unwrap();
            }
        }
        drop(db);

        let upgraded = open_with_cached_schema(path.clone()).unwrap();
        let before_rows = upgraded.list_work_attachments_for_work_item(&work_item_id).unwrap();
        assert_eq!(before_rows.len(), 2);
        assert!(
            before_rows
                .iter()
                .any(|a| a.id == "atc_existing_1" && a.caption == "Before: 3 threads")
        );
        assert!(
            before_rows
                .iter()
                .any(|a| a.id == "atc_existing_2" && a.caption == "Other view")
        );

        let max_seq_before: i64 = upgraded
            .connect()
            .unwrap()
            .query_row("SELECT COALESCE(MAX(sequence), 0) FROM board_changes", [], |row| {
                row.get(0)
            })
            .unwrap();

        let after = upgraded
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("digest_a"),
                caption: "After: 6 threads",
            })
            .unwrap()
            .unwrap();
        assert!(!after.already_stored);
        assert_eq!(
            upgraded
                .list_work_attachments_for_work_item(&work_item_id)
                .unwrap()
                .len(),
            3
        );

        {
            let conn = upgraded.connect().unwrap();
            let max_seq_after: i64 = conn
                .query_row("SELECT COALESCE(MAX(sequence), 0) FROM board_changes", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert!(
                max_seq_after > max_seq_before,
                "board_changes trigger must survive table rebuild"
            );
            assert_eq!(
                index_definitions(&conn),
                indexes_before,
                "every index must survive table rebuild"
            );
            let dup = conn.execute(
                "INSERT INTO work_attachments
                     (id, execution_id, work_item_id, caption, content_digest, media_type,
                      pixel_width, pixel_height, size_bytes, source_name, created_at)
                 VALUES ('atc_dup', ?1, ?2, 'Before: 3 threads', 'digest_a', 'png', 800, 600, 4096, 'before.png', '1700000003')",
                params![execution_id, work_item_id],
            );
            assert!(
                dup.is_err(),
                "exact (execution_id, content_digest, caption) duplicate must fail"
            );
        }
        drop(upgraded);

        let reopened = open_with_cached_schema(path).unwrap();
        assert_eq!(
            reopened
                .list_work_attachments_for_work_item(&work_item_id)
                .unwrap()
                .len(),
            3
        );
        drop(dir);
    }

    #[test]
    fn refuses_past_the_per_execution_cap() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        for n in 0..ATTACHMENT_CAP_PER_EXECUTION {
            db.submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image(&format!("digest-{n}")),
                caption: "",
            })
            .unwrap()
            .unwrap();
        }

        let refusal = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("one-too-many"),
                caption: "",
            })
            .unwrap()
            .expect_err("the cap must refuse, not silently drop");
        assert_eq!(refusal.code, ProposalErrorCode::RateLimited);
    }

    #[test]
    fn reclaimed_tombstones_do_not_count_against_caps() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);

        let mut ids = Vec::new();
        for n in 0..ATTACHMENT_CAP_PER_EXECUTION {
            let stored = db
                .submit_work_attachment(SubmitAttachmentInput {
                    execution_id: &execution_id,
                    work_item_id: &work_item_id,
                    image: &image(&format!("digest-{n}")),
                    caption: "",
                })
                .unwrap()
                .unwrap();
            ids.push(stored.attachment.id);
        }
        assert_eq!(
            db.mark_attachments_reclaimed(&ids).unwrap(),
            ATTACHMENT_CAP_PER_EXECUTION
        );
        assert_eq!(
            count_attachments(&db.connect().unwrap(), &execution_id, &work_item_id).unwrap(),
            (0, 0)
        );

        db.submit_work_attachment(SubmitAttachmentInput {
            execution_id: &execution_id,
            work_item_id: &work_item_id,
            image: &image("after-reclaim"),
            caption: "",
        })
        .unwrap()
        .expect("a reclaimed tombstone must free ingest budget");
    }

    #[test]
    fn reclaim_marks_rows_without_deleting_them() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);
        let stored = db
            .submit_work_attachment(SubmitAttachmentInput {
                execution_id: &execution_id,
                work_item_id: &work_item_id,
                image: &image("aa"),
                caption: "",
            })
            .unwrap()
            .unwrap();

        assert_eq!(
            db.mark_attachments_reclaimed(std::slice::from_ref(&stored.attachment.id))
                .unwrap(),
            1
        );
        let after = db.get_work_attachment(&stored.attachment.id).unwrap().unwrap();
        assert!(after.is_reclaimed(), "the row survives as a tombstone");
        // Idempotent: a second sweep pass must not re-stamp or error.
        assert_eq!(db.mark_attachments_reclaimed(&[stored.attachment.id]).unwrap(), 0);
        assert!(
            db.referenced_attachment_digests().unwrap().is_empty(),
            "a reclaimed row no longer holds its blob alive"
        );
    }

    #[test]
    fn list_for_chain_unions_root_and_revisions_newest_first() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let root = create_test_chore(&db, &product.id, "chain-root");
        let root_exec = create_ready_chore_execution(&db, root.id.clone());
        db.submit_work_attachment(SubmitAttachmentInput {
            execution_id: &root_exec.id,
            work_item_id: &root.id,
            image: &image("root-shot"),
            caption: "root",
        })
        .unwrap()
        .unwrap();

        let revision_id = "task_revision_for_chain_test".to_owned();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
                 VALUES (?1, ?2, 'revision', 'R1', '', 'todo', '1700000000', '1700000000', ?3)",
                rusqlite::params![revision_id, product.id, root.id],
            )
            .unwrap();
        }
        let revision_exec = create_ready_chore_execution(&db, revision_id.clone());
        db.submit_work_attachment(SubmitAttachmentInput {
            execution_id: &revision_exec.id,
            work_item_id: &revision_id,
            image: &image("revision-shot"),
            caption: "revision",
        })
        .unwrap()
        .unwrap();

        let chain = db.list_work_attachments_for_chain(&root.id).unwrap();
        assert_eq!(
            chain.len(),
            2,
            "must include both the root's and the revision's own attachments"
        );
        assert!(
            chain.iter().any(|a| a.work_item_id == root.id && a.caption == "root"),
            "root's own attachment must be present"
        );
        assert!(
            chain
                .iter()
                .any(|a| a.work_item_id == revision_id && a.caption == "revision"),
            "revision's own attachment must be present under its own id, not the root's"
        );

        // A work item outside the chain is not swept in.
        let unrelated = create_test_chore(&db, &product.id, "unrelated");
        let unrelated_exec = create_ready_chore_execution(&db, &unrelated.id);
        db.submit_work_attachment(SubmitAttachmentInput {
            execution_id: &unrelated_exec.id,
            work_item_id: &unrelated.id,
            image: &image("unrelated-shot"),
            caption: "unrelated",
        })
        .unwrap()
        .unwrap();
        let chain_after = db.list_work_attachments_for_chain(&root.id).unwrap();
        assert_eq!(
            chain_after.len(),
            2,
            "an unrelated work item's attachments must not leak in"
        );
    }

    #[test]
    fn retention_candidates_carry_execution_liveness() {
        let (_dir, db) = open_db();
        let (execution_id, work_item_id) = seed(&db);
        db.submit_work_attachment(SubmitAttachmentInput {
            execution_id: &execution_id,
            work_item_id: &work_item_id,
            image: &image("aa"),
            caption: "",
        })
        .unwrap()
        .unwrap();

        let candidates = db.list_retained_attachments().unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(
            candidates[0].is_live,
            "a ready/running execution's evidence must be protected from retention"
        );

        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                params![execution_id],
            )
            .unwrap();
        }
        assert!(!db.list_retained_attachments().unwrap()[0].is_live);
    }
}
