//! Durable state for PRs delivered before their CI finished.
//!
//! A run that is opted in (or one delivering to a PR that is already waiting)
//! ends as soon as its published head is confirmed. The work item then stays
//! `active` until that PR's current head satisfies its required checks. The
//! hold lives here, so it survives a restart and does not depend on whatever
//! policy opted the first run in.
//!
//! A trigger is the single place that keeps the engine from moving a held item
//! to `in_review`: whichever path tries (a cleared CI failure, a resolved
//! conflict, a finished revision), the row goes back to `active`. A person's
//! move is not intercepted and retires the hold instead.
//!
//! States: `waiting` and `failed` hold the item; `satisfied` means the head
//! passed and only the deferred review admission is left; `released` is the
//! finished record.

use super::*;
use crate::pr_terminal_watch::{READ_ONLY_EXECUTION_KINDS_SQL, has_unfinished_writer_in_tx};

pub(crate) const MIGRATION_ID: &str = "20261225_1200_pr_ci_continuations";
pub(crate) const NO_REPAIR_REASON_MIGRATION_ID: &str = "20261225_1300_ci_continuation_no_repair_reason";

pub(crate) fn migrate_no_repair_reason(conn: &Connection) -> Result<()> {
    let has_column: bool = conn
        .prepare("PRAGMA table_info(pr_ci_continuations)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|name| name == "no_repair_reason");
    if !has_column {
        conn.execute_batch("ALTER TABLE pr_ci_continuations ADD COLUMN no_repair_reason TEXT;")?;
    }
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_ci_continuation_opt_ins (
            execution_id TEXT PRIMARY KEY NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pr_ci_continuations (
            pr_url TEXT PRIMARY KEY NOT NULL,
            work_item_id TEXT NOT NULL,
            delivering_item_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            accepted_head TEXT NOT NULL,
            head TEXT NOT NULL,
            review_pending INTEGER NOT NULL,
            state TEXT NOT NULL,
            accepted_at INTEGER NOT NULL,
            state_changed_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS pr_ci_continuations_by_item ON pr_ci_continuations (work_item_id);
        CREATE INDEX IF NOT EXISTS pr_ci_continuations_by_delivering_item
            ON pr_ci_continuations (delivering_item_id);
        CREATE TABLE IF NOT EXISTS pr_ci_continuation_revisions (
            pr_url TEXT NOT NULL,
            revision_id TEXT NOT NULL,
            PRIMARY KEY (pr_url, revision_id)
        );
        CREATE INDEX IF NOT EXISTS pr_ci_continuation_revisions_by_item
            ON pr_ci_continuation_revisions (revision_id);
        CREATE TRIGGER IF NOT EXISTS pr_ci_continuation_holds_review
        AFTER UPDATE OF status ON tasks
        WHEN NEW.status = 'in_review' AND NEW.last_status_actor = 'engine'
             AND EXISTS (
                 SELECT 1 FROM pr_ci_continuations c
                  WHERE c.state IN ('waiting', 'failed')
                    AND (
                        c.work_item_id = NEW.id
                        OR c.delivering_item_id = NEW.id
                        OR EXISTS (
                            SELECT 1 FROM pr_ci_continuation_revisions r
                             WHERE r.pr_url = c.pr_url AND r.revision_id = NEW.id
                        )
                    )
             )
        BEGIN
            UPDATE tasks SET status = 'active' WHERE id = NEW.id;
        END;",
    )?;
    Ok(())
}

/// SQL predicate: the item named by `item_expr` is held for CI.
pub(crate) fn held_sql(item_expr: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM pr_ci_continuations held INDEXED BY pr_ci_continuations_by_item
                   WHERE held.work_item_id = {item_expr} AND held.state != 'released')
          OR EXISTS (SELECT 1 FROM pr_ci_continuations held INDEXED BY pr_ci_continuations_by_delivering_item
                      WHERE held.delivering_item_id = {item_expr} AND held.state != 'released')
          OR EXISTS (SELECT 1 FROM pr_ci_continuation_revisions hr INDEXED BY pr_ci_continuation_revisions_by_item
                      CROSS JOIN pr_ci_continuations held ON held.pr_url = hr.pr_url
                     WHERE hr.revision_id = {item_expr} AND held.state != 'released'))"
    )
}

/// SQL predicate: `item_expr` is a revision whose delivery was accepted into an
/// open CI continuation and that has no unfinished executions left.
pub(crate) fn delivered_revision_sql(item_expr: &str) -> String {
    format!(
        "(EXISTS (
              SELECT 1 FROM pr_ci_continuations c INDEXED BY pr_ci_continuations_by_delivering_item
               WHERE c.state != 'released'
                 AND c.work_item_id != {item_expr}
                 AND c.delivering_item_id = {item_expr}
              UNION ALL
              SELECT 1 FROM pr_ci_continuation_revisions r INDEXED BY pr_ci_continuation_revisions_by_item
              CROSS JOIN pr_ci_continuations c ON c.pr_url = r.pr_url
               WHERE r.revision_id = {item_expr} AND c.state != 'released'
                 AND c.work_item_id != {item_expr}
          )
          AND NOT EXISTS (
              SELECT 1 FROM work_executions e
               WHERE e.work_item_id = {item_expr}
                 AND e.status NOT IN (
                     'completed', 'failed', 'abandoned', 'cancelled', 'orphaned'
                 )
          ))"
    )
}

/// Where a held PR stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiContinuationState {
    Waiting,
    Failed,
    Satisfied,
    Released,
}

/// Why passing checks could not release a hold, read in the release transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiContinuationBlocker {
    MissingHold,
    Released,
    MissingCard,
    CardNotActive(TaskStatus),
    WriterActive,
    LaterWriter,
}

#[derive(Default)]
pub(crate) struct DiagnosticKeys {
    entries: std::collections::HashMap<(String, String), std::collections::HashSet<String>>,
    latest_head: std::collections::HashMap<String, String>,
}

impl WorkDb {
    /// Keep diagnostic memory bounded by the accepted, observed, and latest
    /// diagnostically probed heads of open holds. This state is shared across
    /// clones, and starts fresh after an engine restart so the new log contains
    /// the current reason too.
    pub fn retain_ci_continuation_diagnostics(&self, rows: &[CiContinuation]) {
        let mut state = self.ci_continuation_diagnostics.lock().unwrap();
        state
            .latest_head
            .retain(|url, _| rows.iter().any(|row| &row.pr_url == url));
        let DiagnosticKeys { entries, latest_head } = &mut *state;
        entries.retain(|(url, head), _| {
            rows.iter().any(|row| {
                &row.pr_url == url
                    && (head == &row.head
                        || head == &row.accepted_head
                        || latest_head.get(url).is_some_and(|latest| latest == head))
            })
        });
    }

    /// Whether this is the first report of this head and reason.
    pub fn first_ci_continuation_diagnostic(&self, pr_url: &str, head: &str, reason: &str) -> bool {
        let mut state = self.ci_continuation_diagnostics.lock().unwrap();
        state.latest_head.insert(pr_url.to_owned(), head.to_owned());
        state
            .entries
            .entry((pr_url.to_owned(), head.to_owned()))
            .or_default()
            .insert(reason.to_owned())
    }
}

impl CiContinuationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Failed => "failed",
            Self::Satisfied => "satisfied",
            Self::Released => "released",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "failed" => Self::Failed,
            "satisfied" => Self::Satisfied,
            "released" => Self::Released,
            _ => Self::Waiting,
        }
    }
}

/// One PR delivered ahead of its CI.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiContinuation {
    pub pr_url: String,
    /// The card that owns the PR.
    pub work_item_id: String,
    /// The item whose run delivered; a revision when it differs from the card.
    pub delivering_item_id: String,
    /// The run whose delivery was accepted.
    pub execution_id: String,
    /// The GitHub-confirmed head that run delivered.
    pub accepted_head: String,
    /// The head whose checks are being waited for now.
    pub head: String,
    /// An automated review is still owed once the checks pass.
    pub review_pending: bool,
    pub state: CiContinuationState,
    pub accepted_at: i64,
    pub state_changed_at: i64,
    pub product_id: String,
}

/// Accepting a delivery ahead of CI, as part of recording the run's completion.
#[derive(Debug, Clone, Copy)]
pub struct CiAcceptance<'a> {
    pub head: &'a str,
    pub review_pending: bool,
}

const SELECT: &str = "SELECT c.pr_url, c.work_item_id, c.delivering_item_id, c.execution_id, c.accepted_head,
        c.head, c.review_pending, c.state, c.accepted_at, c.state_changed_at, t.product_id
   FROM pr_ci_continuations c JOIN tasks t ON t.id = c.work_item_id";

fn map(row: &rusqlite::Row<'_>) -> rusqlite::Result<CiContinuation> {
    Ok(CiContinuation {
        pr_url: row.get(0)?,
        work_item_id: row.get(1)?,
        delivering_item_id: row.get(2)?,
        execution_id: row.get(3)?,
        accepted_head: row.get(4)?,
        head: row.get(5)?,
        review_pending: row.get(6)?,
        state: CiContinuationState::parse(&row.get::<_, String>(7)?),
        accepted_at: row.get(8)?,
        state_changed_at: row.get(9)?,
        product_id: row.get(10)?,
    })
}

fn load(conn: &Connection, pr_url: &str) -> Result<Option<CiContinuation>> {
    Ok(conn
        .query_row(&format!("{SELECT} WHERE c.pr_url = ?1"), [pr_url], map)
        .optional()?)
}

/// Write the hold for `delivering`'s accepted delivery. A card already resting
/// in review goes back to `active`.
pub(crate) fn accept_in_tx(
    conn: &Connection,
    delivering: &Task,
    execution_id: &str,
    pr_url: &str,
    acceptance: CiAcceptance<'_>,
) -> Result<()> {
    let card = match delivering.kind {
        TaskKind::Revision => get_chain_root_task(conn, &delivering.id)?.map(|root| root.id),
        _ => None,
    }
    .unwrap_or_else(|| delivering.id.clone());
    let existing_released: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pr_ci_continuations WHERE pr_url = ?1 AND state = 'released')",
        [pr_url],
        |r| r.get(0),
    )?;
    if existing_released {
        conn.execute("DELETE FROM pr_ci_continuation_revisions WHERE pr_url = ?1", [pr_url])?;
    }
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    conn.execute(
        "INSERT INTO pr_ci_continuations (pr_url, work_item_id, delivering_item_id, execution_id,
             accepted_head, head, review_pending, state, accepted_at, state_changed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, 'waiting', ?7, ?7)
         ON CONFLICT(pr_url) DO UPDATE SET
             work_item_id = ?2, delivering_item_id = ?3, execution_id = ?4, accepted_head = ?5, head = ?5,
             review_pending = ?6 OR (state != 'released' AND review_pending),
             state = 'waiting', accepted_at = ?7, state_changed_at = ?7, no_repair_reason = NULL",
        params![
            pr_url,
            card,
            delivering.id,
            execution_id,
            acceptance.head,
            acceptance.review_pending,
            now
        ],
    )?;
    if delivering.id != card {
        conn.execute(
            "INSERT OR IGNORE INTO pr_ci_continuation_revisions (pr_url, revision_id)
             VALUES (?1, ?2)",
            params![pr_url, delivering.id],
        )?;
    }
    crate::task_status_audit::execute(
        conn,
        "hold_for_ci_continuation",
        "engine",
        "UPDATE tasks SET status = 'active', last_status_actor = 'engine', updated_at = ?2
          WHERE id = ?1 AND status = 'in_review' AND deleted_at IS NULL",
        params![card, now_string()],
    )?;
    Ok(())
}

/// The acceptance owed by a delivery that asked for none: a further delivery to
/// a PR that is still held keeps waiting, whichever completion path records it.
pub(crate) fn acceptance_for_held_pr<'a>(
    conn: &Connection,
    pr_url: &str,
    head: Option<&'a str>,
    review_pending: bool,
) -> Result<Option<CiAcceptance<'a>>> {
    let Some(head) = head.filter(|head| !head.is_empty()) else {
        return Ok(None);
    };
    Ok(load(conn, pr_url)?
        .filter(|row| row.state != CiContinuationState::Released)
        .map(|_| CiAcceptance { head, review_pending }))
}

/// Whether a writer run of the chain created after the accepted one could own a
/// newer head. A run that ended `failed`, `abandoned`, `cancelled` or
/// `orphaned` counts only if it recorded a pushed or contributed head; every
/// other run counts, including a `completed` one with no recorded head.
///
/// Trade-off: a run that pushed and then died before any head was recorded does
/// not block release.
fn has_later_writer(conn: &Connection, row: &CiContinuation) -> Result<bool> {
    let mut items = collect_chain_revision_ids_including_deleted(conn, &row.work_item_id)?;
    items.push(row.work_item_id.clone());
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM work_executions later, work_executions accepted
                  WHERE accepted.id = ?1 AND later.id != accepted.id
                    AND later.work_item_id IN (SELECT value FROM json_each(?2))
                    AND later.kind NOT IN ({READ_ONLY_EXECUTION_KINDS_SQL})
                    AND (
                        later.status NOT IN ('failed', 'abandoned', 'cancelled', 'orphaned')
                        OR NULLIF(later.pr_head_after, '') IS NOT NULL
                        OR NULLIF(later.revision_stop_contributed_head, '') IS NOT NULL
                    )
                    AND (
                        CAST(later.created_at AS INTEGER) > CAST(accepted.created_at AS INTEGER)
                        OR (
                            CAST(later.created_at AS INTEGER) = CAST(accepted.created_at AS INTEGER)
                            AND later.rowid > accepted.rowid
                        )
                    ))"
        ),
        params![row.execution_id, serde_json::to_string(&items)?],
        |r| r.get(0),
    )?)
}

fn has_writer(conn: &Connection, row: &CiContinuation) -> Result<bool> {
    if has_unfinished_writer_in_tx(conn, &row.work_item_id)? {
        return Ok(true);
    }
    for revision in collect_chain_revision_ids_including_deleted(conn, &row.work_item_id)? {
        if has_unfinished_writer_in_tx(conn, &revision)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_held_revisions(conn: &Connection, pr_url: &str) -> Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT revision_id FROM pr_ci_continuation_revisions WHERE pr_url = ?1 ORDER BY rowid")?;
    Ok(statement
        .query_map([pr_url], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn release_item_to_in_review_in_tx(
    tx: &Connection,
    pending: &mut PendingEvents,
    item_id: &str,
    now: &str,
) -> Result<bool> {
    let updated = crate::task_status_audit::execute(
        tx,
        "release_ci_continuation",
        "engine",
        "UPDATE tasks SET status = 'in_review', last_status_actor = 'engine', updated_at = ?2
          WHERE id = ?1 AND status = 'active' AND deleted_at IS NULL",
        params![item_id, now],
    )?;
    if updated > 0 {
        crate::held_revision_release::resolve_unplaceable_attention_in_tx(tx, item_id)?;
        crate::revision_comment_release::resolve_after_review_release_in_tx(tx, item_id, now)?;
        cascade_dependents_after_prereq_status_change(pending, tx, item_id, "in_review", now)?;
        let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
            tx,
            pending,
            item_id,
            "ci_continuation_released",
            None,
        )?;
    }
    Ok(updated > 0)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Opt `execution_id` in to ending its run at delivery, before CI finishes.
    /// Nothing else is opted in, so without a call here no new hold is created.
    pub fn opt_in_ci_continuation(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "INSERT OR IGNORE INTO pr_ci_continuation_opt_ins (execution_id, created_at) VALUES (?1, ?2)",
            params![execution_id, boss_engine_utils::epoch_time::now_epoch_secs()],
        )?;
        Ok(())
    }

    /// A stopped or ineligible retry must not inherit an earlier launch's opt-in.
    /// Accepted PR holds are independent and are never removed here.
    pub fn clear_ci_continuation_opt_in(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM pr_ci_continuation_opt_ins WHERE execution_id = ?1",
            [execution_id],
        )?;
        Ok(())
    }

    pub fn is_ci_continuation_opted_in(&self, execution_id: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM pr_ci_continuation_opt_ins WHERE execution_id = ?1)",
            [execution_id],
            |r| r.get(0),
        )?)
    }

    /// Whether `pr_url` still waits on CI, so a further delivery to it must
    /// keep waiting too.
    pub fn ci_continuation_holds_pr(&self, pr_url: &str) -> Result<bool> {
        Ok(self
            .ci_continuation(pr_url)?
            .is_some_and(|row| row.state != CiContinuationState::Released))
    }

    /// Whether an automated review of this item must wait for CI. Unlike
    /// [`Self::is_ci_continuation_held`] this is false once the head has passed
    /// and only the review admission is left.
    pub fn ci_continuation_blocks_review(&self, work_item_id: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM pr_ci_continuations c
                  WHERE c.state IN ('waiting', 'failed')
                    AND (
                        c.work_item_id = ?1
                        OR c.delivering_item_id = ?1
                        OR EXISTS (
                            SELECT 1 FROM pr_ci_continuation_revisions r
                             WHERE r.pr_url = c.pr_url AND r.revision_id = ?1
                        )
                    )
             )",
            [work_item_id],
            |r| r.get(0),
        )?)
    }

    pub fn is_ci_continuation_held(&self, work_item_id: &str) -> Result<bool> {
        let held = held_sql("?1");
        Ok(self
            .connect()?
            .query_row(&format!("SELECT {held}"), [work_item_id], |r| r.get(0))?)
    }

    /// Whether `revision_id` is a revision whose delivery was accepted into an
    /// open CI continuation and whose runs have all reached a terminal state.
    /// Such a revision is only waiting on CI to pass before its review gate and
    /// must not block a follow-up CI fix.
    pub fn is_delivered_ci_continuation_revision(&self, revision_id: &str) -> Result<bool> {
        let delivered = delivered_revision_sql("?1");
        Ok(self
            .connect()?
            .query_row(&format!("SELECT {delivered}"), [revision_id], |r| r.get(0))?)
    }

    pub fn ci_continuation(&self, pr_url: &str) -> Result<Option<CiContinuation>> {
        let conn = self.connect()?;
        load(&conn, pr_url)
    }

    /// Every hold that has not been released.
    pub fn open_ci_continuations(&self) -> Result<Vec<CiContinuation>> {
        self.query_vec(
            &format!("{SELECT} WHERE c.state != 'released' ORDER BY c.accepted_at"),
            [],
            map,
        )
    }

    /// Held cards the merge poller owes ordinary open-PR upkeep, whether or
    /// not a fixing run is working on them.
    pub fn list_ci_continuation_candidates(&self) -> Result<Vec<PendingMergeCheck>> {
        self.query_pending_merge_checks(
            "t.status = 'active'
               AND t.id IN (SELECT work_item_id FROM pr_ci_continuations WHERE state != 'released')",
        )
    }

    /// Drop holds that no longer apply: the card is finished or deleted, or a
    /// person moved it. Returns the dropped rows.
    pub fn retire_finished_ci_continuations(&self) -> Result<Vec<CiContinuation>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(&format!(
            "{SELECT} WHERE c.state != 'released' AND (
                 t.deleted_at IS NOT NULL
                 OR t.status IN ('done', 'archived')
                 OR (t.status NOT IN ('active', 'blocked') AND t.last_status_actor != 'engine')
             )"
        ))?;
        let rows = statement.query_map([], map)?.collect::<rusqlite::Result<Vec<_>>>()?;
        for row in &rows {
            conn.execute(
                "DELETE FROM pr_ci_continuation_revisions WHERE pr_url = ?1",
                [&row.pr_url],
            )?;
            conn.execute("DELETE FROM pr_ci_continuations WHERE pr_url = ?1", [&row.pr_url])?;
        }
        Ok(rows)
    }

    /// Whether nothing will move a held PR by itself: the card is `active`
    /// (a blocked card already says why) and no run is writing to the PR.
    pub fn is_ci_continuation_idle(&self, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Some(row) = load(&conn, pr_url)? else {
            return Ok(false);
        };
        let active = query_task(&conn, &row.work_item_id)?.is_some_and(|card| card.status == TaskStatus::Active);
        Ok(active && !has_writer(&conn, &row)?)
    }

    /// Record what `head` shows. The clock restarts only when the head or the
    /// state changes. Returns whether either did.
    pub fn observe_ci_continuation(&self, pr_url: &str, head: &str, state: CiContinuationState) -> Result<bool> {
        let changed = self.connect()?.execute(
            "UPDATE pr_ci_continuations SET head = ?2, state = ?3, state_changed_at = ?4,
                    no_repair_reason = CASE WHEN ?3 = 'failed' THEN no_repair_reason ELSE NULL END
              WHERE pr_url = ?1 AND state != 'released'
                AND (head != ?2 OR state != ?3)
                AND NOT (state = 'satisfied' AND head = ?2 AND ?3 = 'waiting')",
            params![
                pr_url,
                head,
                state.as_str(),
                boss_engine_utils::epoch_time::now_epoch_secs()
            ],
        )?;
        Ok(changed > 0)
    }

    /// Record or clear why CI watch will not start an automatic repair for a
    /// held PR (for example `opt_out_label`, `suppressed` or
    /// `waiting_main_ci`). Returns whether the row changed.
    pub fn set_ci_continuation_no_repair_reason(&self, pr_url: &str, reason: Option<&str>) -> Result<bool> {
        let changed = self.connect()?.execute(
            "UPDATE pr_ci_continuations
                SET no_repair_reason = ?2
              WHERE pr_url = ?1
                AND state IN ('waiting', 'failed')
                AND COALESCE(no_repair_reason, '') != COALESCE(?2, '')",
            params![pr_url, reason],
        )?;
        Ok(changed > 0)
    }

    /// `head` satisfied its required checks. Releases the hold unless the card
    /// is blocked, a run is still writing to the PR, or a newer head came from
    /// a run that never delivered it. A card that owes no review advances to
    /// `in_review` here; otherwise the hold rests `satisfied` until the caller
    /// has admitted the review and calls [`Self::finish_ci_continuation`].
    pub fn satisfy_ci_continuation(&self, pr_url: &str, head: &str) -> Result<Option<CiContinuation>> {
        Ok(self.satisfy_ci_continuation_with_reason(pr_url, head)?.ok())
    }

    /// Like [`Self::satisfy_ci_continuation`], retaining the exact refusal for diagnostics.
    pub fn satisfy_ci_continuation_with_reason(
        &self,
        pr_url: &str,
        head: &str,
    ) -> Result<std::result::Result<CiContinuation, CiContinuationBlocker>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(mut row) = load(&tx, pr_url)? else {
            return Ok(Err(CiContinuationBlocker::MissingHold));
        };
        if row.state == CiContinuationState::Released {
            return Ok(Err(CiContinuationBlocker::Released));
        }
        let Some(card) = query_task(&tx, &row.work_item_id)? else {
            return Ok(Err(CiContinuationBlocker::MissingCard));
        };
        let already_satisfied_in_review =
            row.state == CiContinuationState::Satisfied && head == row.head && card.status == TaskStatus::InReview;
        if already_satisfied_in_review {
            return Ok(Ok(row));
        }
        if card.status != TaskStatus::Active {
            return Ok(Err(CiContinuationBlocker::CardNotActive(card.status)));
        }
        if has_writer(&tx, &row)? {
            return Ok(Err(CiContinuationBlocker::WriterActive));
        }
        if head != row.accepted_head && has_later_writer(&tx, &row)? {
            return Ok(Err(CiContinuationBlocker::LaterWriter));
        }
        row.head = head.to_owned();
        row.state = if row.review_pending {
            CiContinuationState::Satisfied
        } else {
            CiContinuationState::Released
        };
        tx.execute(
            "UPDATE pr_ci_continuations SET head = ?2, state = ?3, state_changed_at = ?4 WHERE pr_url = ?1",
            params![
                pr_url,
                head,
                row.state.as_str(),
                boss_engine_utils::epoch_time::now_epoch_secs()
            ],
        )?;
        let mut pending = PendingEvents::new();
        if !row.review_pending {
            let now = now_string();
            let mut items = vec![row.work_item_id.clone()];
            if row.delivering_item_id != row.work_item_id {
                items.push(row.delivering_item_id.clone());
            }
            for revision_id in collect_held_revisions(&tx, pr_url)? {
                if !items.contains(&revision_id) {
                    items.push(revision_id);
                }
            }
            for item in &items {
                release_item_to_in_review_in_tx(&tx, &mut pending, item, &now)?;
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(Ok(row))
    }

    pub fn finish_ci_continuation(&self, pr_url: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(row) = load(&tx, pr_url)? else {
            return Ok(());
        };
        let updated = tx.execute(
            "UPDATE pr_ci_continuations SET state = 'released' WHERE pr_url = ?1 AND state = 'satisfied'",
            [pr_url],
        )?;
        let mut pending = PendingEvents::new();
        if updated > 0 {
            let now = now_string();
            for revision_id in collect_held_revisions(&tx, pr_url)? {
                if revision_id == row.work_item_id || revision_id == row.delivering_item_id {
                    continue;
                }
                if !has_unfinished_writer_in_tx(&tx, &revision_id)? {
                    release_item_to_in_review_in_tx(&tx, &mut pending, &revision_id, &now)?;
                }
            }
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(())
    }
}

/// Stamp each held card with what it is waiting for.
///
/// A `failed` hold is projected as `failed_needs_attention` when no automatic
/// repair is scheduled: CI watch recorded why it started none, the product opted
/// out of `auto_pr_maintenance`, or a conflict resolution is holding the slot.
pub(crate) fn attach_ci_continuation_state<'a>(
    conn: &Connection,
    items: impl Iterator<Item = &'a mut Task>,
) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT c.work_item_id,
                CASE
                    WHEN c.state = 'failed' AND (
                        c.no_repair_reason IS NOT NULL
                        OR COALESCE(p.auto_pr_maintenance_enabled, 1) = 0
                        OR EXISTS (
                            SELECT 1 FROM conflict_resolutions cr
                             WHERE cr.work_item_id = c.work_item_id
                               AND cr.status IN ('pending', 'running')
                        )
                    ) THEN 'failed_needs_attention'
                    ELSE c.state
                END
           FROM pr_ci_continuations c
           JOIN tasks t ON t.id = c.work_item_id
           LEFT JOIN products p ON p.id = t.product_id
          WHERE c.state IN ('waiting', 'failed')",
    )?;
    let states = statement
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
    for item in items {
        item.ci_continuation = states.get(&item.id).cloned();
    }
    Ok(())
}
