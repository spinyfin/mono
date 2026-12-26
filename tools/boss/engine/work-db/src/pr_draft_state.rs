//! The last draft state each PR was seen in, so the work item history can show
//! a person publishing a PR, or returning it to draft, on GitHub.
//!
//! The engine's own creation and publication of a draft are recorded by
//! [`super::draft_publication`]. This records only the changes it did not make.
//! Nothing here affects publication or merging.
use super::draft_publication::{
    DRAFT_PUBLISHED_PROPERTY, DRAFT_RETURNED_PROPERTY, MARKED_READY_BASIS, OBSERVED_BASIS, audit, load,
    record_published_in_tx,
};
use super::draft_publication_watch::STALE_OBSERVATION_SECS;
use super::*;

pub(crate) const MIGRATION_ID: &str = "20261225_0900_pr_draft_states";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_draft_states (
            pr_url TEXT PRIMARY KEY NOT NULL,
            work_item_id TEXT NOT NULL,
            is_draft INTEGER NOT NULL,
            mark_ready_sent_at INTEGER
        );",
    )?;
    Ok(())
}

pub(super) fn set(conn: &Connection, pr_url: &str, work_item_id: &str, is_draft: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO pr_draft_states (pr_url, work_item_id, is_draft, mark_ready_sent_at) VALUES (?1, ?2, ?3, NULL)
         ON CONFLICT(pr_url) DO UPDATE SET is_draft = excluded.is_draft, mark_ready_sent_at = NULL",
        params![pr_url, work_item_id, is_draft],
    )?;
    Ok(())
}

/// Whether `pr_url` has a recorded draft state.
pub(super) fn last_seen_is_draft(conn: &Connection, pr_url: &str) -> Result<Option<bool>> {
    Ok(conn
        .query_row(
            "SELECT is_draft FROM pr_draft_states WHERE pr_url = ?1",
            params![pr_url],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether a request to publish `pr_url` went out recently enough that a
/// publication seen now should be attributed to it.
pub(super) fn mark_ready_sent_within(conn: &Connection, pr_url: &str, now: i64) -> Result<bool> {
    let sent_at: Option<i64> = conn
        .query_row(
            "SELECT mark_ready_sent_at FROM pr_draft_states WHERE pr_url = ?1",
            params![pr_url],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(sent_at.is_some_and(|at| now - at < STALE_OBSERVATION_SECS))
}

/// Clear a stale `mark_ready_sent_at` when a sufficiently later observation
/// still shows the PR is a draft, so a person publishing it later is credited
/// to them.
fn clear_expired_mark_ready(conn: &Connection, pr_url: &str, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE pr_draft_states SET mark_ready_sent_at = NULL
         WHERE pr_url = ?1 AND mark_ready_sent_at IS NOT NULL AND (?2 - mark_ready_sent_at) >= ?3",
        params![pr_url, now, STALE_OBSERVATION_SECS],
    )?;
    Ok(())
}

/// Whether the engine published `pr_url` so recently that GitHub may still
/// report it as a draft.
fn publication_may_lag(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    published_at: Option<&str>,
    now: i64,
) -> Result<bool> {
    let recent = published_at
        .and_then(|at| at.parse::<i64>().ok())
        .is_some_and(|at| now - at < STALE_OBSERVATION_SECS);
    if !recent {
        return Ok(false);
    }
    let basis: Option<String> = conn
        .query_row(
            "SELECT basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property = ?2 AND new_value = ?3
             ORDER BY id DESC LIMIT 1",
            params![work_item_id, DRAFT_PUBLISHED_PROPERTY, pr_url],
            |r| r.get(0),
        )
        .optional()?;
    Ok(basis.as_deref() == Some(MARKED_READY_BASIS))
}

fn observe(conn: &Connection, pr_url: &str, is_draft: bool, now: i64) -> Result<()> {
    let publication = load(conn, pr_url)?;
    if publication.as_ref().is_some_and(|row| row.published_at.is_none()) {
        if is_draft {
            // Still a draft after the lag window: do not keep blaming the
            // engine if a person publishes it later.
            clear_expired_mark_ready(conn, pr_url, now)?;
        } else {
            // Record the publication even if the publisher's watches skip this
            // item (for example if it finishes or is reconciled on demand).
            record_published_in_tx(conn, pr_url, None, OBSERVED_BASIS, now)?;
        }
        return Ok(());
    }
    let stored: Option<(String, bool)> = conn
        .query_row(
            "SELECT work_item_id, is_draft FROM pr_draft_states WHERE pr_url = ?1",
            params![pr_url],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // A publication recorded before states were kept says the PR was ready.
    let known = stored.or_else(|| publication.as_ref().map(|row| (row.work_item_id.clone(), false)));
    let Some((work_item_id, was_draft)) = known else {
        // The first sighting is only a baseline: nothing is known to have changed.
        let owner: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks WHERE pr_url = ?1 AND deleted_at IS NULL
                 ORDER BY kind = 'revision', created_at, id LIMIT 1",
                params![pr_url],
                |r| r.get(0),
            )
            .optional()?;
        return match owner {
            Some(owner) => set(conn, pr_url, &owner, is_draft),
            None => Ok(()),
        };
    };
    if was_draft == is_draft {
        return Ok(());
    }
    if is_draft {
        let published_at = publication.as_ref().and_then(|row| row.published_at.as_deref());
        if publication_may_lag(conn, &work_item_id, pr_url, published_at, now)? {
            return Ok(());
        }
        audit(conn, &work_item_id, DRAFT_RETURNED_PROPERTY, pr_url, OBSERVED_BASIS)?;
    } else {
        audit(conn, &work_item_id, DRAFT_PUBLISHED_PROPERTY, pr_url, OBSERVED_BASIS)?;
    }
    set(conn, pr_url, &work_item_id, is_draft)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Note whether each PR was just seen as a draft, recording any change the
    /// engine did not make itself. Each pair is `(pr_url, is_draft)`.
    pub fn observe_pr_draft_states(&self, observed: &[(&str, bool)], now: i64) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for (pr_url, is_draft) in observed {
            observe(&tx, pr_url, *is_draft, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Note that a request to publish `pr_url` is about to go out (`true`) at
    /// `now`, or that GitHub did not act on it (`false`). A publication first
    /// seen within the lag window of an unanswered request is attributed to
    /// the engine, not a person.
    pub fn note_draft_mark_ready(&self, pr_url: &str, sent: bool, now: i64) -> Result<()> {
        let sent_at = sent.then_some(now);
        self.connect()?.execute(
            "INSERT INTO pr_draft_states (pr_url, work_item_id, is_draft, mark_ready_sent_at)
             SELECT pr_url, work_item_id, 1, ?2 FROM pr_draft_publications WHERE pr_url = ?1
             ON CONFLICT(pr_url) DO UPDATE SET mark_ready_sent_at = excluded.mark_ready_sent_at",
            params![pr_url, sent_at],
        )?;
        Ok(())
    }
}
