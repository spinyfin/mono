//! Hand a conflict found while a merge was requested to conflict resolution.
//!
//! **Invariant: resolving merge conflicts is the engine's job.** However the
//! engine learns that a PR with a standing merge request conflicts (GitHub's
//! typed refusal of a merge, a probe that reads the PR as conflicting, or a
//! merge queue that rejected it), the person is never asked to resolve it or
//! to request the merge again. The request stays active, the card enters the
//! resolving state, the engine resolves the conflict, and the merge poller
//! continues the same request. The only conflicts that come back to the
//! person are the ones the engine could not resolve, with the reason.
//!
//! Every observation is named by a [`ConflictSource`] and takes one of two
//! steps here:
//!
//!   - [`start_resolution`] and its variants put the card into the resolving
//!     state. For a conflict GitHub's mergeability also shows, that is enough:
//!     the mergeability poll starts the resolution.
//!   - [`report_conflict`] also records that a fix is *owed*. A queue
//!     rejection or a refused merge can name a conflict that mergeability
//!     never shows (the queue tests the PR together with the PRs ahead of it),
//!     so the poll alone would wait forever, or read the PR as clean and end
//!     the request. While a fix is owed the merge is not requested again.
//!
//! The engine half is `conflict_watch::resolve_conflict`, the one place that
//! starts a resolution. Every merge-poller sweep runs
//! `conflict_watch::resume_owed_resolution`, which calls it for owed fixes.
//! Repeated signals never duplicate a resolution that is running or queued.
//!
//! This module holds the database half so the app's Merge handler, the merge
//! poller and the conflict watcher share one rule. See
//! `tools/boss/docs/merge-intent.md`, "Conflicts are the engine's job".

use anyhow::Result;
use boss_protocol::MergeIntent;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{ConflictDeferralEnd, WorkDb};

/// [`crate::GithubMergeIntent::status`] for a submission GitHub refused for a
/// merge conflict. The person's request stands while the engine resolves it.
pub const GITHUB_SUBMISSION_CONFLICTED: &str = "merge_conflict";

macro_rules! conflict_sources {
    ($($(#[$doc:meta])* $variant:ident => $name:literal,)+) => {
        /// Where the engine learned of a merge conflict.
        ///
        /// Declared through one macro so [`ConflictSource::ALL`] cannot miss a
        /// variant: the routing tests run every source through the engine.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ConflictSource {
            $($(#[$doc])* $variant,)+
        }

        impl ConflictSource {
            pub const ALL: &'static [ConflictSource] = &[$(ConflictSource::$variant,)+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(ConflictSource::$variant => $name,)+
                }
            }
        }
    };
}

conflict_sources! {
    /// The merge poller read the PR as conflicting with its base.
    MergeabilityPoll => "mergeability_poll",
    /// GitHub's merge queue removed the PR because of a conflict.
    MergeQueueRejection => "merge_queue_rejection",
    /// Trunk's merge queue rejected the PR because of a conflict.
    TrunkQueueEviction => "trunk_queue_eviction",
    /// The person's Merge request was refused, or found the PR conflicting.
    MergeClick => "merge_click",
    /// A merge waiting for checks found the PR conflicting.
    WaitingMerge => "waiting_merge",
    /// GitHub refused the merge the engine requested again for a standing request.
    MergeRetryRefused => "merge_retry_refused",
    /// GitHub refused to turn auto-merge back on for a newer request.
    AutoMergeRearmRefused => "auto_merge_rearm_refused",
}

impl std::fmt::Display for ConflictSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the caller knows about a conflict on a PR with a merge request.
pub struct ConflictEvidence<'a> {
    /// The conflict is established (GitHub's mergeability, or its typed
    /// refusal of the request). Otherwise resolution starts only for a
    /// conflict the ledger was already holding back.
    pub confirmed: bool,
    /// The PR's base branch when the caller knows it.
    pub base_branch: Option<&'a str>,
    /// The PR's current head SHA when the caller probed it, so recording a
    /// standing merge request stamps `approved_head_sha` even if the poller
    /// has not yet written `tasks.pr_head_sha`.
    pub head_sha: Option<&'a str>,
}

/// A conflict that was handed to resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionHandoff {
    /// The base branch the resolution rebases onto.
    pub base_branch: String,
    /// A resolution was already running or queued, so the watcher adds none.
    pub resolution_already_running: bool,
}

/// Put the card into the resolving state for `pr_url` and release any
/// conflict the ledger was holding back for this request. Returns `None` when
/// the card could not enter the resolving state (so the caller keeps its
/// error), when it is already resolving, or when the conflict is unconfirmed
/// and nothing was deferred. Already-resolving observations perform no writes.
///
/// This never creates a revision and never records or ends the merge request:
/// the caller owns the request it is keeping.
pub fn start_resolution(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
) -> Option<ResolutionHandoff> {
    start_resolution_inner(work_db, work_item_id, pr_url, evidence, false)
}

/// Start confirmed conflict resolution only when a standing merge request
/// already exists for `pr_url`. Callers keep their own publication of the
/// board change; this is the shared policy for the poller, conflict watcher,
/// and queue-eviction paths.
pub fn start_resolution_for_standing_request(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    base_branch: Option<&str>,
) -> bool {
    if !matches!(work_db.active_merge_intent(work_item_id, pr_url), Ok(Some(_))) {
        return false;
    }
    start_resolution(
        work_db,
        work_item_id,
        pr_url,
        &ConflictEvidence {
            confirmed: true,
            base_branch,
            head_sha: None,
        },
    )
    .is_some()
}

/// Like [`start_resolution`], but also records (or replaces) the standing
/// `merge_intents` row in the same database transaction. If either write fails,
/// neither takes effect and `None` is returned.
pub fn start_resolution_with_intent(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
) -> Option<ResolutionHandoff> {
    start_resolution_inner(work_db, work_item_id, pr_url, evidence, true)
}

fn start_resolution_inner(
    work_db: &WorkDb,
    work_item_id: &str,
    pr_url: &str,
    evidence: &ConflictEvidence<'_>,
    record_intent: bool,
) -> Option<ResolutionHandoff> {
    let deferral = match work_db.open_conflict_deferral(work_item_id) {
        Ok(deferral) => deferral.filter(|deferral| deferral.pr_url == pr_url),
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge conflict: could not read the deferred conflict");
            None
        }
    };
    if deferral.is_none() && !evidence.confirmed {
        return None;
    }
    let base_branch = deferral
        .as_ref()
        .map(|deferral| deferral.base_branch.as_str())
        .filter(|base| !base.is_empty())
        .or(evidence.base_branch.filter(|base| !base.is_empty()))
        .map(str::to_owned)
        .or_else(|| {
            work_db
                .latest_conflict_attempt_for_work_item(work_item_id)
                .ok()
                .flatten()
                .filter(|attempt| attempt.pr_url == pr_url && !attempt.base_branch.is_empty())
                .map(|attempt| attempt.base_branch)
        })
        .unwrap_or_else(|| "main".to_owned());
    if !record_intent && work_db.merge_conflict_resolution_requested(work_item_id, pr_url).ok()? {
        return None;
    }
    let started = if record_intent {
        work_db.start_merge_conflict_resolution_with_intent_at_head(
            work_item_id,
            pr_url,
            &base_branch,
            evidence.head_sha,
        )
    } else {
        work_db.start_merge_conflict_resolution(work_item_id, pr_url, &base_branch)
    };
    match started {
        Ok(true) => {}
        Ok(false) => return None,
        Err(err) => {
            tracing::warn!(%work_item_id, ?err, "merge conflict: could not start resolution for the merge request");
            return None;
        }
    }
    if deferral.is_some()
        && let Err(err) = work_db.end_conflict_deferral(work_item_id, ConflictDeferralEnd::MergeRequested)
    {
        // The durable request also releases the deferral on the next watcher pass.
        tracing::warn!(%work_item_id, %pr_url, ?err, "merge conflict: deferred conflict will be released by the poller");
    }
    Some(ResolutionHandoff {
        base_branch,
        resolution_already_running: work_db.has_live_conflict_revision_for_pr(pr_url).unwrap_or(false),
    })
}

pub(crate) const OWED_FIX_MIGRATION_ID: &str = "20261215_0930_merge_conflict_owed_fixes";

/// Idempotent: creates `merge_conflict_owed_fixes`, one row per merge request
/// holding the latest conflict a queue or a refused merge reported for it.
///
/// Whether the fix is still owed is derived (see [`OPEN_OWED_FIX_SQL`]), so a
/// row needs no cleanup: it stops counting once the request ends, the head
/// moves, or a resolution succeeds.
pub(crate) fn migrate_owed_fixes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_conflict_owed_fixes (
             merge_intent_id TEXT    PRIMARY KEY NOT NULL REFERENCES merge_intents(id) ON DELETE CASCADE,
             source          TEXT    NOT NULL,
             head_sha        TEXT,
             observed_at     INTEGER NOT NULL,
             declined_reason TEXT
         );",
    )?;
    crate::merge_blocking::install_journal_triggers(conn)
}

/// Metadata key mirroring the `merge_conflict_engine_owned` kill switch, so
/// SQL readers and every crate that holds a [`WorkDb`] see one value.
const ENGINE_OWNED_METADATA_KEY: &str = "merge_conflict_engine_owned";

/// Whether the engine owns conflicts found during a requested merge. Missing
/// metadata keeps it enabled (the default-on flag's behavior).
pub(crate) fn engine_owns_conflicts(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [ENGINE_OWNED_METADATA_KEY],
        |row| row.get(0),
    )?)
}

/// Whether someone has asked to merge `work_item_id` and its conflicts are
/// the engine's to resolve.
pub(crate) fn merge_waits_on_conflicts(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(engine_owns_conflicts(conn)?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND status = 'active')",
            [work_item_id],
            |row| row.get(0),
        )?)
}

/// An owed fix `o` for the active request `mi` on the task `t` that nothing
/// has settled yet: the PR still has the head that conflicted, and no
/// resolution finished since the conflict was reported. The resolution that
/// produced that very head does not count, even when it is recorded later: the
/// sweep that settles it may also be the one whose merge is refused.
const OPEN_OWED_FIX_SQL: &str = "FROM merge_conflict_owed_fixes o
     JOIN merge_intents mi ON mi.id = o.merge_intent_id AND mi.status = 'active'
     JOIN tasks t ON t.id = mi.work_item_id AND t.pr_url = mi.pr_url AND t.deleted_at IS NULL
    WHERE (NULLIF(TRIM(o.head_sha), '') IS NULL
           OR NULLIF(TRIM(t.pr_head_sha), '') IS NULL
           OR LOWER(TRIM(o.head_sha)) = LOWER(TRIM(t.pr_head_sha)))
      AND NOT EXISTS (
          SELECT 1 FROM conflict_resolutions cr
           WHERE cr.work_item_id = mi.work_item_id
             AND cr.pr_url = mi.pr_url
             AND cr.status = 'succeeded'
             AND cr.event_source != 'speculative_predicted'
             AND CAST(cr.finished_at AS INTEGER) >= o.observed_at
             AND NOT COALESCE(NULLIF(cr.head_sha_after, '') = o.head_sha
                              AND cr.head_sha_after != cr.head_sha_before, 0))";

/// A conflict reported for a standing merge request that no resolution has
/// settled yet.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OwedConflictFix {
    pub merge_intent_id: String,
    /// The [`ConflictSource`] that reported it.
    pub source: String,
    /// The head it was reported for, when the reporter knew it.
    pub head_sha: Option<String>,
    /// When the conflict was reported, in Unix seconds.
    pub observed_at: i64,
    /// Why the engine could not resolve it. The request then waits for the
    /// person; until this is set the fix is the engine's to make.
    pub declined_reason: Option<String>,
    /// Why the latest attempt stopped, when one ended without resolving the
    /// conflict since it was reported.
    pub stopped_attempt_reason: Option<String>,
}

/// The unsettled conflict for each of `ids` that has one, keyed by work item.
/// The caller has checked the kill switch.
pub(crate) fn owed_fixes_on(conn: &Connection, ids: &[&str]) -> Result<Vec<(String, OwedConflictFix)>> {
    let placeholders = crate::merge_blocking::sql_placeholders(ids.len());
    let mut owed_stmt = conn.prepare(&format!(
        "SELECT mi.work_item_id, o.merge_intent_id, o.source, o.observed_at, o.declined_reason, mi.pr_url, o.head_sha
           {OPEN_OWED_FIX_SQL} AND mi.work_item_id IN ({placeholders})"
    ))?;
    let mut latest_attempt = conn.prepare(
        "SELECT status, failure_reason, CAST(finished_at AS INTEGER) >= ?3 FROM conflict_resolutions
          WHERE work_item_id = ?1 AND pr_url = ?2
            AND event_source NOT IN ('speculative_predicted', 'ci_merge_rebase')
            AND status != 'deferred' AND deferral_end_reason IS NULL
          ORDER BY CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1",
    )?;
    let mut rows = owed_stmt.query(rusqlite::params_from_iter(ids.iter().copied()))?;
    let mut owed = Vec::new();
    while let Some(row) = rows.next()? {
        let work_item_id: String = row.get(0)?;
        let pr_url: String = row.get(5)?;
        let mut fix = OwedConflictFix {
            merge_intent_id: row.get(1)?,
            source: row.get(2)?,
            head_sha: row.get(6)?,
            observed_at: row.get(3)?,
            declined_reason: row.get(4)?,
            stopped_attempt_reason: None,
        };
        let latest = latest_attempt
            .query_row(params![work_item_id, pr_url, fix.observed_at], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<bool>>(2)?.unwrap_or(false),
                ))
            })
            .optional()?;
        if let Some((status, reason, true)) = latest
            && conflict_attempt_stopped(&status, reason.as_deref())
            && !conflict_attempt_will_be_retried(reason.as_deref())
        {
            fix.stopped_attempt_reason = Some(reason.unwrap_or_default());
        }
        owed.push((work_item_id, fix));
    }
    Ok(owed)
}

/// Whether a conflict attempt ended without resolving the conflict and
/// without a newer attempt taking its place.
pub(crate) fn conflict_attempt_stopped(status: &str, failure_reason: Option<&str>) -> bool {
    status == "failed"
        || (status == "abandoned"
            && !matches!(
                failure_reason,
                Some(
                    crate::merge_conflict_merging::SUPERSEDED_STALE_HEAD
                        | crate::CONFLICT_RESTART_ORPHAN_REASON
                        | "superseded_by_newer_attempt"
                        | "retry_abandoned_still_conflicting"
                )
            ))
}

/// Whether an attempt ended before any fix was tried, for a cause that can
/// clear on its own. The next sweep tries again, up to a fixed number of
/// times, so this is not yet a conflict the engine could not resolve.
pub(crate) fn conflict_attempt_will_be_retried(failure_reason: Option<&str>) -> bool {
    failure_reason.is_some_and(|reason| reason.starts_with(crate::REVISION_CREATE_TRANSIENT_REASON))
}

/// The unsettled conflict reported for the active request on `work_item_id`,
/// or `None` when there is none or the kill switch is off.
pub(crate) fn owed_fix_on(conn: &Connection, work_item_id: &str) -> Result<Option<OwedConflictFix>> {
    if !engine_owns_conflicts(conn)? {
        return Ok(None);
    }
    Ok(owed_fixes_on(conn, &[work_item_id])?.pop().map(|(_, fix)| fix))
}

/// Record that `intent` is owed a conflict fix at `head_sha`. The same
/// conflict reported again keeps its first report time and any reason the
/// engine already gave, so repeats neither postpone the fix nor hide why it
/// stopped.
pub(crate) fn owe_fix(
    conn: &Connection,
    intent: &MergeIntent,
    source: ConflictSource,
    head_sha: Option<&str>,
    observed_at: i64,
) -> Result<bool> {
    if !engine_owns_conflicts(conn)? {
        return Ok(false);
    }
    if owed_fix_on(conn, &intent.work_item_id)?.is_some() {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO merge_conflict_owed_fixes(merge_intent_id, source, head_sha, observed_at, declined_reason)
         VALUES (?1, ?2, ?3, ?4, NULL)
         ON CONFLICT(merge_intent_id) DO UPDATE SET
             source = excluded.source, head_sha = excluded.head_sha,
             observed_at = excluded.observed_at, declined_reason = NULL",
        params![intent.id, source.as_str(), head_sha, observed_at],
    )?;
    Ok(true)
}

/// A conflict on `pr_url` found by anything other than GitHub's mergeability.
pub struct ConflictReport<'a> {
    pub source: ConflictSource,
    pub work_item_id: &'a str,
    pub pr_url: &'a str,
    pub base_branch: Option<&'a str>,
    /// The head the conflict was reported for, when the caller knows it.
    pub head_sha: Option<&'a str>,
}

/// What [`report_conflict`] did with a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictReportOutcome {
    /// The engine owes a fix and the request stands. `card_changed` is true
    /// when this report put the card into the resolving state, so the caller
    /// publishes the board change.
    Owed { card_changed: bool },
    /// Nothing was recorded: no merge request stands for the PR, or the
    /// `merge_conflict_engine_owned` kill switch is off.
    NotOwned,
}

/// Keep the standing merge request for a conflict the engine was told about,
/// record that the engine owes a fix, and show the card as resolving.
pub fn report_conflict(work_db: &WorkDb, report: &ConflictReport<'_>) -> Result<ConflictReportOutcome> {
    if !work_db.merge_conflict_engine_owned()? {
        return Ok(ConflictReportOutcome::NotOwned);
    }
    let Some(intent) = work_db.active_merge_intent(report.work_item_id, report.pr_url)? else {
        return Ok(ConflictReportOutcome::NotOwned);
    };
    work_db.owe_merge_conflict_fix(&intent, report.source, report.head_sha)?;
    let card_changed =
        start_resolution_for_standing_request(work_db, report.work_item_id, report.pr_url, report.base_branch);
    tracing::info!(
        work_item_id = %report.work_item_id,
        pr_url = %report.pr_url,
        intent_id = %intent.id,
        source = %report.source,
        head_sha = report.head_sha.unwrap_or("unknown"),
        "merge conflict: the merge request stands and the engine owes it a conflict fix",
    );
    Ok(ConflictReportOutcome::Owed { card_changed })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_merge_conflict_engine_owned(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![ENGINE_OWNED_METADATA_KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }

    /// Whether the `merge_conflict_engine_owned` kill switch is on.
    pub fn merge_conflict_engine_owned(&self) -> Result<bool> {
        engine_owns_conflicts(&*self.connect()?)
    }

    /// The unsettled conflict reported for the active request on the item.
    pub fn owed_merge_conflict_fix(&self, work_item_id: &str) -> Result<Option<OwedConflictFix>> {
        owed_fix_on(&*self.connect()?, work_item_id)
    }

    fn owe_merge_conflict_fix(
        &self,
        intent: &MergeIntent,
        source: ConflictSource,
        head_sha: Option<&str>,
    ) -> Result<bool> {
        let now = crate::now_string().parse().unwrap_or_default();
        owe_fix(&*self.connect()?, intent, source, head_sha, now)
    }

    /// Record why the engine cannot resolve the conflict on the active
    /// request, so the card names that reason and the person decides. Leaves
    /// the resolving state. A new head or a new merge request starts over.
    pub fn decline_owed_merge_conflict_fix(&self, work_item_id: &str, reason: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(owed) = owed_fix_on(&tx, work_item_id)? else {
            return Ok(false);
        };
        if owed.declined_reason.is_some() {
            return Ok(false);
        }
        tx.execute(
            "UPDATE merge_conflict_owed_fixes SET declined_reason = ?2 WHERE merge_intent_id = ?1",
            params![
                owed.merge_intent_id,
                crate::merge_conflict_merging::human_reason(reason)
            ],
        )?;
        crate::merge_conflict_merging::stop(&tx, work_item_id, reason)?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkItemPatch;

    const PR: &str = "https://github.com/example/repo/pull/42";

    fn in_review_chore() -> (WorkDb, String) {
        let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Handoff");
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Standing request");
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        (db, task.id)
    }

    #[test]
    fn standing_request_helper_projects_only_when_a_merge_request_exists() {
        let (db, id) = in_review_chore();
        assert!(
            !start_resolution_for_standing_request(&db, &id, PR, Some("main")),
            "no standing request: do not project resolving"
        );
        assert!(!db.merge_conflict_resolution_requested(&id, PR).unwrap());

        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        assert!(start_resolution_for_standing_request(&db, &id, PR, Some("release")));
        assert!(db.merge_conflict_resolution_requested(&id, PR).unwrap());
        let crate::WorkItem::Chore(task) = db.get_work_item(&id).unwrap() else {
            panic!("chore");
        };
        assert_eq!(task.merge_queue_state.as_deref(), Some("resolving_conflicts"));
        let detail = task.merge_queue_detail.expect("status label");
        assert!(detail.contains("Resolving conflicts with release"), "{detail}");
    }

    #[test]
    fn standing_request_helper_does_not_reproject_an_already_resolving_card() {
        let (db, id) = in_review_chore();
        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        assert!(start_resolution_for_standing_request(&db, &id, PR, Some("main")));
        assert!(
            !start_resolution_for_standing_request(&db, &id, PR, Some("main")),
            "already resolving: callers must not publish again"
        );
        assert!(db.merge_conflict_resolution_requested(&id, PR).unwrap());
    }

    /// The card as the board reads it, through the incremental projection.
    fn card(db: &WorkDb, id: &str) -> boss_protocol::Task {
        let crate::WorkItem::Chore(task) = db.get_work_item(id).unwrap() else {
            panic!("chore");
        };
        db.get_work_tree(&task.product_id)
            .unwrap()
            .chores
            .into_iter()
            .find(|chore| chore.id == id)
            .unwrap()
    }

    fn next_step(db: &WorkDb, id: &str) -> (String, Option<String>) {
        let blocking = card(db, id).merge_blocking_state.expect("a conflict explanation");
        (blocking.kind, blocking.next_actor)
    }

    /// A merge request whose PR GitHub's queue removed for `reason`, while
    /// GitHub still reads the PR as mergeable.
    fn rejected_by_the_queue(reason: &str, at: i64) -> (WorkDb, String) {
        let (db, id) = in_review_chore();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'head', pr_mergeable_state = 'mergeable' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE merge_intents SET created_at = '1'", [])
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&id, PR, reason, at, Some("head"))
            .unwrap();
        (db, id)
    }

    fn now() -> i64 {
        crate::now_string().parse().unwrap()
    }

    #[test]
    fn a_queue_conflict_keeps_the_request_and_is_the_engines_to_resolve() {
        // An hour after the queue removal, past the dequeue settling window,
        // with GitHub reading the unchanged head as mergeable: the owed fix
        // still holds the request.
        let (db, id) = rejected_by_the_queue("merge_conflict", now() - 3600);

        let intent = db.active_merge_intent(&id, PR).unwrap().expect("the request stands");
        assert!(db.merge_intent_repair_pending(&intent).unwrap());
        let owed = db.owed_merge_conflict_fix(&id).unwrap().expect("a fix is owed");
        assert_eq!(owed.source, ConflictSource::MergeQueueRejection.as_str());
        assert_eq!(owed.head_sha.as_deref(), Some("head"));
        assert_eq!(
            next_step(&db, &id),
            ("resolving_conflict".to_owned(), Some("boss".to_owned()))
        );
    }

    #[test]
    fn a_queue_ci_failure_owes_no_conflict_fix() {
        let (db, id) = rejected_by_the_queue("failed_checks", now());
        assert_eq!(db.owed_merge_conflict_fix(&id).unwrap(), None);
    }

    #[test]
    fn repeated_reports_keep_the_first_report_and_its_outcome() {
        let first = now() - 900;
        let (db, id) = rejected_by_the_queue("merge_conflict", first);
        let report = ConflictReport {
            source: ConflictSource::MergeRetryRefused,
            work_item_id: &id,
            pr_url: PR,
            base_branch: Some("main"),
            head_sha: Some("head"),
        };
        report_conflict(&db, &report).unwrap();
        assert!(
            db.decline_owed_merge_conflict_fix(&id, "both sides rewrote the file")
                .unwrap()
        );
        report_conflict(&db, &report).unwrap();

        let owed = db.owed_merge_conflict_fix(&id).unwrap().unwrap();
        assert_eq!(owed.observed_at, first);
        assert_eq!(owed.declined_reason.as_deref(), Some("both sides rewrote the file"));
    }

    #[test]
    fn a_new_head_or_a_finished_resolution_settles_the_owed_fix() {
        let (db, id) = rejected_by_the_queue("merge_conflict", now() - 60);
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = 'rebased' WHERE id = ?1", [&id])
            .unwrap();
        assert_eq!(db.owed_merge_conflict_fix(&id).unwrap(), None, "the branch moved");

        for (before, after, settles, case) in [
            (None, None, true, "the conflict was resolved"),
            (Some("head"), Some("head"), true, "there was nothing left to resolve"),
            (
                Some("older"),
                Some("head"),
                false,
                "an earlier fix made the head that conflicts now",
            ),
        ] {
            let (db, id) = rejected_by_the_queue("merge_conflict", now() - 60);
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO conflict_resolutions(id, product_id, work_item_id, pr_url, pr_number, head_branch,
                         base_branch, status, head_sha_before, head_sha_after, created_at, finished_at, event_source)
                     SELECT 'crz_done', product_id, id, pr_url, 42, 'feature', 'main', 'succeeded', ?2, ?3,
                            CAST(unixepoch() AS TEXT), CAST(unixepoch() AS TEXT), 'pr_mergeability'
                       FROM tasks WHERE id = ?1",
                    rusqlite::params![id, before, after],
                )
                .unwrap();
            assert_eq!(db.owed_merge_conflict_fix(&id).unwrap().is_none(), settles, "{case}");
        }
    }

    #[test]
    fn only_an_unresolvable_conflict_reaches_the_person_and_names_why() {
        let (db, id) = rejected_by_the_queue("merge_conflict", now());
        // Warm the board first: the decline alone has to refresh the card.
        assert_eq!(next_step(&db, &id).1.as_deref(), Some("boss"));

        assert!(
            db.decline_owed_merge_conflict_fix(&id, "both sides rewrote the file")
                .unwrap()
        );

        let blocking = card(&db, &id).merge_blocking_state.unwrap();
        assert_eq!(blocking.next_actor.as_deref(), Some("human"));
        assert!(
            serde_json::to_string(&blocking)
                .unwrap()
                .contains("both sides rewrote the file"),
            "{blocking:?}"
        );
        assert!(
            db.active_merge_intent(&id, PR).unwrap().is_some(),
            "the request stands, so fixing the branch is enough to merge"
        );

        // Asking again is a new request, owed its own attempt.
        db.record_merge_intent(&id, PR, Some("head")).unwrap();
        assert_eq!(db.owed_merge_conflict_fix(&id).unwrap(), None);
    }

    #[test]
    fn the_kill_switch_restores_the_previous_hand_back() {
        let (db, id) = rejected_by_the_queue("merge_conflict", now());
        db.set_merge_conflict_engine_owned(false).unwrap();

        assert_eq!(db.owed_merge_conflict_fix(&id).unwrap(), None);
        let report = ConflictReport {
            source: ConflictSource::MergeRetryRefused,
            work_item_id: &id,
            pr_url: PR,
            base_branch: None,
            head_sha: None,
        };
        assert_eq!(report_conflict(&db, &report).unwrap(), ConflictReportOutcome::NotOwned);
    }

    #[test]
    fn a_queue_that_rejects_every_resolved_head_reaches_the_person() {
        let (db, id) = rejected_by_the_queue("merge_conflict", now());
        let product_id = card(&db, &id).product_id;
        let attempt = |round: i64| {
            db.insert_conflict_resolution(
                crate::ConflictResolutionInsertInput::builder()
                    .product_id(&product_id)
                    .work_item_id(&id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger(format!("base-{round}"))
                    .head_sha_before(format!("head-{round}"))
                    .build(),
            )
            .unwrap()
            .unwrap()
        };
        let limit = crate::conflict_res::MERGE_REQUEST_RESOLUTION_LIMIT;
        for round in 0..limit {
            let resolved = attempt(round);
            assert_eq!(resolved.status, "pending", "round {round}");
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE conflict_resolutions SET status = 'succeeded', head_sha_after = ?2 WHERE id = ?1",
                    rusqlite::params![resolved.id, format!("head-{}", round + 1)],
                )
                .unwrap();
        }

        let stopped = attempt(limit);

        assert_eq!(stopped.status, "abandoned");
        assert_eq!(
            stopped.failure_reason.as_deref(),
            Some(crate::MERGE_REQUEST_LIMIT_REASON)
        );
    }
}
