//! Which draft PRs the engine is watching, and what their execution history
//! says about them.
//!
//! A draft *intent* is recorded when the engine tells a run with no PR yet to
//! open one as a draft. It lets ownership be recorded later even if the run
//! stopped before reporting the PR it opened. A draft the engine never asked
//! for is never adopted.
use super::draft_publication::{DraftBlocker, DraftPublication, load, pushes_commits};
use super::*;
use crate::schema_init::table_has_column;

pub(crate) const MIGRATION_ID: &str = "20261223_1827_pr_draft_intents";
pub(crate) const INTENT_EXECUTION_MIGRATION_ID: &str = "20261224_2335_pr_draft_intent_execution";

/// Trunk intent state: merge requested while the PR was a draft the engine has
/// yet to publish.
pub const TRUNK_INTENT_AWAITING_PUBLICATION: &str = "boss:awaiting_publication";

/// How long after publication an observation may still say "draft".
pub(super) const STALE_OBSERVATION_SECS: i64 = 600;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_draft_intents (
            work_item_id TEXT PRIMARY KEY NOT NULL,
            manual INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );",
    )?;
    // The head each run published, as GitHub confirmed it to that run.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_draft_published_heads (
            pr_url TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            head TEXT NOT NULL,
            PRIMARY KEY (pr_url, execution_id)
        );",
    )?;
    Ok(())
}

pub(crate) fn migrate_intent_execution(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "pr_draft_intents", "execution_id")? {
        conn.execute_batch("ALTER TABLE pr_draft_intents ADD COLUMN execution_id TEXT;")?;
    }
    if !table_has_column(conn, "pr_draft_intents", "expected_branch")? {
        conn.execute_batch("ALTER TABLE pr_draft_intents ADD COLUMN expected_branch TEXT;")?;
    }
    Ok(())
}

/// One PR whose draft state the engine still has something to learn about.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DraftWatch {
    pub pr_url: String,
    pub product_id: String,
    pub work_item_id: String,
    /// `tasks.pr_head_observation_generation`, read before the PR is probed.
    pub head_generation: i64,
    /// A person publishes this one, so it never needs probing on its own.
    pub manual: bool,
    /// Ownership is recorded. Otherwise only an intent exists.
    pub owned: bool,
    /// When only an intent exists, the branch the requesting run was expected
    /// to push. A draft on any other branch is not adopted.
    pub expected_branch: Option<String>,
}

/// What the PR-writing executions of one PR say about its delivery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftProducers {
    /// One is queued, starting, running or waiting on a person.
    pub pending: bool,
    /// The newest started one, when it finished with its work delivered.
    pub delivered_by: Option<String>,
    /// The head that delivery covers, recorded when the run published it.
    /// `None` when no published head was ever recorded.
    pub delivered_head: Option<String>,
}

struct Producer {
    id: String,
    status: String,
    outcome: Option<String>,
    started: bool,
}

/// PR-writing executions of the owning item, of other items bound to the PR
/// and of all their revisions, newest first.
fn producers(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Vec<Producer>> {
    let mut statement = conn.prepare(
        "WITH RECURSIVE family(id) AS (
             SELECT ?1
             UNION SELECT id FROM tasks WHERE pr_url = ?2
             UNION SELECT t.id FROM tasks t JOIN family f ON t.parent_task_id = f.id WHERE t.kind = 'revision'
         )
         SELECT e.id, e.kind, e.status, e.run_done_outcome, e.started_at IS NOT NULL
         FROM work_executions e JOIN family f ON e.work_item_id = f.id
         ORDER BY CAST(COALESCE(e.started_at, e.created_at) AS INTEGER) DESC, e.rowid DESC",
    )?;
    let rows = statement
        .query_map(params![work_item_id, pr_url], |r| {
            Ok((
                r.get::<_, String>(1)?,
                Producer {
                    id: r.get(0)?,
                    status: r.get(2)?,
                    outcome: r.get(3)?,
                    started: r.get(4)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut producers = Vec::new();
    for (kind, producer) in rows {
        if pushes_commits(&kind.parse().map_err(anyhow::Error::msg)?) {
            producers.push(producer);
        }
    }
    Ok(producers)
}

impl Producer {
    /// Queued, starting, running or waiting on a person.
    fn pending(&self) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "ready" | "waiting_dependency" | "claimed" | "running" | "waiting_human"
        )
    }

    fn delivered(&self, declarations_required: bool) -> bool {
        self.status == "completed" && (!declarations_required || self.outcome.as_deref() == Some("delivered"))
    }
}

/// The run whose result says whether the PR's head is delivered: the newest
/// started one. A run that had nothing to change says nothing either way.
fn newest_applicable(producers: &[Producer]) -> Option<&Producer> {
    producers
        .iter()
        .find(|p| p.started && p.outcome.as_deref() != Some("no_changes_needed"))
}

/// Why execution history forbids publishing `row`'s stored delivery. A delivery
/// with no execution was accepted by a person, so only unfinished runs hold it.
pub(super) fn producer_hold(
    conn: &Connection,
    row: &DraftPublication,
    declarations_required: bool,
) -> Result<Option<DraftBlocker>> {
    let producers = producers(conn, &row.work_item_id, &row.pr_url)?;
    let delivering = row.delivered_execution_id.as_deref();
    if producers
        .iter()
        .any(|p| p.pending() && Some(p.id.as_str()) != delivering)
    {
        return Ok(Some(DraftBlocker::ProducerActive));
    }
    let superseded = delivering.is_some_and(|delivering| {
        newest_applicable(&producers).is_some_and(|p| p.id != delivering && !p.delivered(declarations_required))
    });
    Ok(superseded.then_some(DraftBlocker::Superseded))
}

/// The head `execution_id` delivered: the one it published, else the one its
/// completion verified, else the last one any run published.
fn delivered_head(conn: &Connection, pr_url: &str, execution_id: &str) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT COALESCE(
             (SELECT head FROM pr_draft_published_heads WHERE pr_url = ?1 AND execution_id = ?2),
             (SELECT NULLIF(pr_head_after, '') FROM work_executions WHERE id = ?2),
             (SELECT head FROM pr_draft_published_heads WHERE pr_url = ?1 ORDER BY rowid DESC LIMIT 1))",
        params![pr_url, execution_id],
        |r| r.get(0),
    )?)
}

fn producer_state(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    declarations_required: bool,
) -> Result<DraftProducers> {
    let producers = producers(conn, work_item_id, pr_url)?;
    let pending = producers.iter().any(Producer::pending);
    let delivered_by = newest_applicable(&producers)
        .filter(|p| p.delivered(declarations_required))
        .map(|p| p.id.clone());
    let delivered_head = match delivered_by.as_deref() {
        Some(id) => delivered_head(conn, pr_url, id)?,
        None => None,
    };
    Ok(DraftProducers {
        pending,
        delivered_by,
        delivered_head,
    })
}

pub(super) fn producer_state_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    declarations_required: bool,
) -> Result<DraftProducers> {
    producer_state(conn, work_item_id, pr_url, declarations_required)
}

/// Whether `pr_url` still has an unadopted draft intent, so a Merge press
/// would need the PR's observed head branch to decide adoption.
pub fn draft_pr_adoption_pending(conn: &Connection, pr_url: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM pr_draft_intents i
             JOIN tasks t ON t.id = i.work_item_id
             LEFT JOIN work_executions e ON e.id = i.execution_id
             WHERE t.pr_url = ?1 AND t.deleted_at IS NULL
               AND (i.execution_id IS NULL OR e.status NOT IN ('failed', 'cancelled', 'orphaned'))
         ) AND NOT EXISTS (
             SELECT 1 FROM pr_draft_publications WHERE pr_url = ?1
         )",
        params![pr_url],
        |r| r.get(0),
    )?)
}

/// The intent of the item bound to `pr_url`, if one was recorded and its
/// requesting execution did not end in failure, cancellation, or orphanhood.
/// When `branch_gate_enabled` is true and the intent/work-item has known
/// expected branches, only adopts when `head_branch` is provided and matches
/// one of those branches via [`boss_engine_storage_values::branch_identity::head_identifies_any_branch`].
fn intent_for_pr(
    conn: &Connection,
    pr_url: &str,
    head_branch: Option<&str>,
    branch_gate_enabled: bool,
) -> Result<Option<(String, bool)>> {
    let row: Option<(String, bool, Option<String>)> = conn
        .query_row(
            "SELECT i.work_item_id, i.manual, i.expected_branch FROM pr_draft_intents i
             JOIN tasks t ON t.id = i.work_item_id
             LEFT JOIN work_executions e ON e.id = i.execution_id
             WHERE t.pr_url = ?1 AND t.deleted_at IS NULL
               AND (i.execution_id IS NULL OR e.status NOT IN ('failed', 'cancelled', 'orphaned'))",
            params![pr_url],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((work_item_id, manual, expected_branch)) = row else {
        return Ok(None);
    };
    if branch_gate_enabled && let Some(expected) = expected_branch.filter(|s| !s.is_empty()) {
        let mut branches = crate::pr_binding::query_primary_execution_branches(conn, &work_item_id)?;
        if !branches.contains(&expected) {
            branches.push(expected);
        }
        let matches = head_branch.is_some_and(|head| {
            boss_engine_storage_values::branch_identity::head_identifies_any_branch(head, &branches)
        });
        if !matches {
            return Ok(None);
        }
    }
    Ok(Some((work_item_id, manual)))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Remember that `work_item_id`'s run was told to open its PR as a draft.
    pub fn record_draft_pr_intent(&self, work_item_id: &str, manual: bool) -> Result<()> {
        self.record_draft_pr_intent_for_execution(work_item_id, manual, None, None)
    }

    /// Remember that `execution_id` on `work_item_id` was told to open its PR
    /// as a draft on `expected_branch`.
    pub fn record_draft_pr_intent_for_execution(
        &self,
        work_item_id: &str,
        manual: bool,
        execution_id: Option<&str>,
        expected_branch: Option<&str>,
    ) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO pr_draft_intents (work_item_id, manual, created_at, execution_id, expected_branch)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(work_item_id) DO UPDATE SET
                 manual = excluded.manual,
                 execution_id = excluded.execution_id,
                 expected_branch = excluded.expected_branch",
            params![work_item_id, manual, now_string(), execution_id, expected_branch],
        )?;
        Ok(())
    }

    /// Whether the draft asked of `work_item_id` is left for a person to
    /// publish. `None` when no draft was asked for.
    pub fn draft_pr_intent(&self, work_item_id: &str) -> Result<Option<bool>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT manual FROM pr_draft_intents WHERE work_item_id = ?1",
                params![work_item_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn clear_draft_pr_intent(&self, work_item_id: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM pr_draft_intents WHERE work_item_id = ?1",
            params![work_item_id],
        )?;
        Ok(())
    }

    /// Record the head GitHub confirmed `execution_id` published to `pr_url`.
    pub fn record_draft_pr_published_head(&self, pr_url: &str, execution_id: &str, head: &str) -> Result<()> {
        self.connect()?.execute(
            "INSERT OR REPLACE INTO pr_draft_published_heads (pr_url, execution_id, head) VALUES (?1, ?2, ?3)",
            params![pr_url, execution_id, head],
        )?;
        Ok(())
    }

    /// Drop the heads recorded for `execution_id`, so its delivery is read
    /// from the head its completion verified.
    pub fn forget_draft_pr_published_heads(&self, execution_id: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM pr_draft_published_heads WHERE execution_id = ?1",
            params![execution_id],
        )?;
        Ok(())
    }

    /// Unpublished owned drafts, and PRs of items with an unused intent. Items
    /// that are finished, archived, deleted or bound to another PR are no
    /// longer watched.
    pub fn draft_publication_watches(&self) -> Result<Vec<DraftWatch>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(
            "SELECT p.pr_url, p.work_item_id, t.pr_head_observation_generation, p.manual, 1, t.product_id, NULL
             FROM pr_draft_publications p JOIN tasks t ON t.id = p.work_item_id
             WHERE p.published_at IS NULL AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
               AND COALESCE(t.pr_url, p.pr_url) IN ('', p.pr_url)
             UNION ALL
             SELECT t.pr_url, t.id, t.pr_head_observation_generation, i.manual, 0, t.product_id, i.expected_branch
             FROM pr_draft_intents i JOIN tasks t ON t.id = i.work_item_id
             WHERE COALESCE(t.pr_url, '') != '' AND t.deleted_at IS NULL AND t.status NOT IN ('done', 'archived')
               AND NOT EXISTS (SELECT 1 FROM pr_draft_publications p WHERE p.pr_url = t.pr_url)",
        )?;
        Ok(statement
            .query_map([], |r| {
                Ok(DraftWatch {
                    pr_url: r.get(0)?,
                    work_item_id: r.get(1)?,
                    head_generation: r.get(2)?,
                    manual: r.get(3)?,
                    owned: r.get(4)?,
                    product_id: r.get(5)?,
                    expected_branch: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Resolve open `kind` attention items of items that are no longer watched.
    /// Returns their `(product_id, work_item_id)`.
    pub fn resolve_unwatched_draft_attentions(
        &self,
        kind: &str,
        watches: &[DraftWatch],
    ) -> Result<Vec<(String, String)>> {
        let open = self.list_open_attention_items_of_kind(kind)?;
        let mut resolved = Vec::new();
        for work_item_id in open.into_iter().filter_map(|item| item.work_item_id) {
            if watches.iter().any(|watch| watch.work_item_id == work_item_id) {
                continue;
            }
            let product_id = self.connect()?.query_row(
                "SELECT product_id FROM tasks WHERE id = ?1",
                params![work_item_id],
                |r| r.get::<_, String>(0),
            )?;
            self.resolve_work_item_attention_kind(&work_item_id, kind)?;
            resolved.push((product_id, work_item_id));
        }
        Ok(resolved)
    }

    /// `declarations_required` is false only when runs are not asked to declare
    /// delivery, in which case a completed run is the delivery.
    pub fn draft_pr_producers(
        &self,
        pr_url: &str,
        work_item_id: &str,
        declarations_required: bool,
    ) -> Result<DraftProducers> {
        let conn = self.connect()?;
        producer_state(&conn, work_item_id, pr_url, declarations_required)
    }

    /// Whether a merge of `pr_url` must wait for the engine to publish it. Also
    /// true just after publication, while observations may still say "draft".
    pub fn draft_publication_holds_merge(&self, pr_url: &str, now: i64) -> Result<bool> {
        let conn = self.connect()?;
        Ok(load(&conn, pr_url)?.is_some_and(|row| {
            !row.manual
                && row
                    .published_at
                    .is_none_or(|at| at.parse::<i64>().is_ok_and(|at| now - at < STALE_OBSERVATION_SECS))
        }))
    }

    /// Park a Trunk merge request on a draft the engine has yet to publish.
    /// Publication hands it to the queue poller to submit. Returns whether it
    /// was parked, checked and written together so publication cannot slip
    /// between the two.
    pub fn hold_trunk_intent_for_draft(&self, intent_id: &str, pr_url: &str) -> Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE trunk_merge_intents SET last_trunk_state = ?3, last_trunk_state_at = ?4
             WHERE id = ?1 AND status = 'active' AND EXISTS (
                 SELECT 1 FROM pr_draft_publications
                 WHERE pr_url = ?2 AND published_at IS NULL AND manual = 0)",
            params![intent_id, pr_url, TRUNK_INTENT_AWAITING_PUBLICATION, now_string()],
        )? == 1)
    }

    /// Whether `pr_url` has an unused draft intent, so adopting it needs the
    /// PR's observed head branch.
    pub fn draft_pr_adoption_pending(&self, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        draft_pr_adoption_pending(&conn, pr_url)
    }

    /// A person asked to merge `pr_url` while it is a draft. If the engine
    /// publishes it, take the request as accepting `head` once no run is left to
    /// deliver it, and allow another attempt after a refusal. Returns whether
    /// the merge must wait for publication.
    pub fn accept_draft_pr_for_merge(&self, pr_url: &str, head: &str, now: i64) -> Result<bool> {
        self.accept_draft_pr_for_merge_with_policy(pr_url, head, None, true, now)
    }

    /// Variant of [`Self::accept_draft_pr_for_merge`] that verifies the draft's
    /// observed `head_branch` against the intent and work item's execution
    /// branches when `branch_gate_enabled` is true.
    pub fn accept_draft_pr_for_merge_with_policy(
        &self,
        pr_url: &str,
        head: &str,
        head_branch: Option<&str>,
        branch_gate_enabled: bool,
        now: i64,
    ) -> Result<bool> {
        if self.draft_publication(pr_url)?.is_none() {
            let (intent, last_seen_draft) = {
                let conn = self.connect()?;
                (
                    intent_for_pr(&conn, pr_url, head_branch, branch_gate_enabled)?,
                    super::pr_draft_state::last_seen_is_draft(&conn, pr_url)?,
                )
            };
            let Some((work_item_id, manual)) = intent else {
                return Ok(false);
            };
            // Do not adopt a PR already observed as ready as a draft from a
            // leftover intent.
            if last_seen_draft == Some(false) {
                self.clear_draft_pr_intent(&work_item_id)?;
                return Ok(false);
            }
            self.record_draft_pr_adopted(pr_url, &work_item_id, manual)?;
            self.clear_draft_pr_intent(&work_item_id)?;
        }
        let Some(row) = self.draft_publication(pr_url)? else {
            return Ok(false);
        };
        if row.published_at.is_none() && !row.manual && !head.is_empty() {
            self.connect()?.execute(
                "UPDATE pr_draft_publications
                 SET stopped = 0, attempts = 0, next_attempt_at = NULL, claim_token = claim_token + 1
                 WHERE pr_url = ?1 AND stopped = 1",
                params![pr_url],
            )?;
            if !self.draft_pr_producers(pr_url, &row.work_item_id, false)?.pending {
                self.accept_draft_pr_delivery(pr_url, head, None)?;
            }
        }
        self.draft_publication_holds_merge(pr_url, now)
    }
}
