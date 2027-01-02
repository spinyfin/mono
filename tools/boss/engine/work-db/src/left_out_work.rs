//! What becomes of work left out of a PR.
//!
//! Every left-out item ends up filed as follow-up work or dropped. This module
//! holds the proposed outcome stored on a saved suggestion (`candidate_tasks`),
//! the card that asks the owner to decide, and what each answer does. It adds no
//! second store: filing goes through the candidate acceptance path and the
//! ordinary dependency edges, and dropping records a final owner rejection.
//!
//! With `left_out_work_outcomes` on, each left-out item offers three choices and
//! every one of them decides it: leave it out and file a follow-up, leave it out
//! and drop it, or fix it in this PR. Saved `later` work that no review finding
//! covers gets the same card on the originating item before its PR can merge.
//! Cards stored with the two older labels are not changed.

use std::collections::HashSet;

use boss_protocol::{
    CREATED_VIA_DEFERRED_SCOPE_PREFIX, CandidateRejectReason, CandidateReviewVerdict, CreateRevisionInput,
    CreationTrigger, DeferredScopeProposalPayload, FollowupPart, GatekeeperRefusal, LEFT_OUT_DROP, LEFT_OUT_FILE,
    OperatorAnswer, OperatorAnswerType, OperatorChoiceItem, OperatorQuestion, OperatorQuestionRecord, ProposedOutcome,
    ScopeDeferralStatus,
};

use super::*;
use crate::candidate_decisions::open_task_duplicate;
use crate::candidate_tasks::{
    CandidateIntake, CandidateIntakeOutcome, CandidateTask, candidate_origins_in_tx, get_candidate_in_tx,
    intake_candidate_in_transaction,
};
use crate::finding_confirmation::{
    SCOPE_BULK_FIX_ALL, SCOPE_FIX, display_worker_evidence, is_per_item_scope_decision, resolve_question_subject,
};
use crate::gatekeeper_guard::refuse;
use crate::left_out_filing::{close_as_duplicate_in_tx, file_candidate_in_tx};
use crate::origin_gaps::QUESTION_KIND_ORIGIN_GAP;
use crate::question_dedup::{ItemAnswerContext, ItemAnswerEffect};
use crate::schema_init::table_has_column;
use crate::task_status_audit::WriteAttribution;

/// Why a dropped suggestion was closed, as recorded on it. Only a person's
/// answer is attributed to the repo owner.
pub(crate) fn drop_reason(actor: &str) -> &'static str {
    if actor == boss_protocol::LAST_STATUS_ACTOR_HUMAN {
        "The repo owner chose to drop this work."
    } else {
        "A recorded answer chose to drop this work."
    }
}

/// Why a suggestion saved or released in order to file it was touched.
const FILED_BY_ANSWER: &str = "Filed by the answer about this left-out work.";

/// Whether left-out work must be filed or dropped. The engine mirrors the
/// runtime flag into `metadata`; no row means the default, on.
pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::LEFT_OUT_WORK_OUTCOMES_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the live flag at boot and on set/unset for question transactions.
    pub fn set_left_out_work_outcomes(&self, enabled: bool) -> Result<()> {
        self.set_metadata(
            boss_feature_flags::LEFT_OUT_WORK_OUTCOMES_FLAG,
            if enabled { "true" } else { "false" },
        )
    }
}

pub(crate) fn migrate_proposed_outcome(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "candidate_tasks", "proposed_outcome")? {
        conn.execute_batch("ALTER TABLE candidate_tasks ADD COLUMN proposed_outcome TEXT")?;
    }
    Ok(())
}

pub(crate) fn stored_outcome(conn: &Connection, candidate_id: &str) -> Result<Option<ProposedOutcome>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT proposed_outcome FROM candidate_tasks WHERE id = ?1",
            [candidate_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(outcome) => Ok(Some(outcome)),
        Err(err) => {
            tracing::warn!(candidate_id, %err, "ignoring an unreadable proposed outcome");
            Ok(None)
        }
    }
}

pub(crate) fn store_outcome(conn: &Connection, candidate_id: &str, outcome: &ProposedOutcome) -> Result<()> {
    conn.execute(
        "UPDATE candidate_tasks SET proposed_outcome = ?2, updated_at = ?3 WHERE id = ?1",
        params![candidate_id, serde_json::to_string(outcome)?, now_string()],
    )?;
    Ok(())
}

pub(crate) fn store_outcome_if_absent(conn: &Connection, candidate_id: &str, outcome: &ProposedOutcome) -> Result<()> {
    conn.execute(
        "UPDATE candidate_tasks SET proposed_outcome = ?2 WHERE id = ?1 AND proposed_outcome IS NULL",
        params![candidate_id, serde_json::to_string(outcome)?],
    )?;
    Ok(())
}

/// Keep the outcome the worker proposed for a saved item, assuming one when it
/// proposed none.
pub(crate) fn store_proposed_outcome(
    conn: &Connection,
    candidate_id: &str,
    payload: &DeferredScopeProposalPayload,
) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    match &payload.proposed_outcome {
        Some(outcome) => {
            let unreviewed: bool = conn.query_row(
                "SELECT state = 'unreviewed' AND NOT EXISTS
                 (SELECT 1 FROM candidate_reviews WHERE candidate_id = ?1 AND verdict IS NOT NULL)
                 FROM candidate_tasks WHERE id = ?1",
                [candidate_id],
                |row| row.get(0),
            )?;
            if unreviewed {
                store_outcome(conn, candidate_id, outcome)
            } else {
                store_outcome_if_absent(conn, candidate_id, outcome)
            }
        }
        None => store_outcome_if_absent(conn, candidate_id, &default_outcome(&payload.summary, &payload.reason)),
    }
}

/// Whether the coordinator's review of this suggestion must settle what becomes
/// of it: it is work left out of an item that has not finished.
pub(crate) fn review_needs_outcome(conn: &Connection, candidate_id: &str) -> Result<bool> {
    if !enabled(conn)? {
        return Ok(false);
    }
    for origin in candidate_origins_in_tx(conn, candidate_id)? {
        if crate::deferred_scope::is_deferral_candidate_source_key(&origin.source_key)
            && !crate::dep_helpers::unfinished_origin_dependency(conn, &origin.work_item_id)?.is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The outcome a review settles on, refusing a verdict that would leave the
/// left-out item undecided or drop it without the owner. A `file` without parts,
/// or a `drop` without a reason, confirms what is already proposed.
pub(crate) fn reviewed_outcome(
    conn: &Connection,
    candidate_id: &str,
    verdict: CandidateReviewVerdict,
    reason: Option<CandidateRejectReason>,
    follow_up: Option<&ProposedOutcome>,
) -> Result<Option<ProposedOutcome>> {
    let invalid = |message: &str| refuse(GatekeeperRefusal::InvalidResolution, message);
    let required = review_needs_outcome(conn, candidate_id)?;
    let approved_to_file = crate::left_out_filing::has_approval(conn, candidate_id)?;
    if verdict != CandidateReviewVerdict::Keep {
        if follow_up.is_some() {
            return Err(invalid("Only KEEP takes a follow-up outcome."));
        }
        if approved_to_file && verdict == CandidateReviewVerdict::Raise {
            return Err(invalid(
                "The repo owner already approved filing this work; KEEP it and split it with --follow-up file --parts-file.",
            ));
        }
        if required && verdict == CandidateReviewVerdict::Raise {
            return Err(invalid(
                "The owner already decides this on the origin; KEEP it with --follow-up.",
            ));
        }
        if approved_to_file
            && !matches!(
                reason,
                Some(CandidateRejectReason::Duplicate | CandidateRejectReason::AlreadyDone)
            )
        {
            return Err(invalid(
                "The repo owner already approved filing this work; KEEP it and split it with --follow-up file --parts-file.",
            ));
        }
        if required
            && !matches!(
                reason,
                Some(CandidateRejectReason::Duplicate | CandidateRejectReason::AlreadyDone)
            )
        {
            return Err(invalid(
                "Only the owner drops left-out work; KEEP it with --follow-up drop --drop-reason instead.",
            ));
        }
        return Ok(None);
    }
    let outcome = match follow_up {
        None => None,
        Some(ProposedOutcome::File { parts }) if parts.is_empty() => match stored_outcome(conn, candidate_id)? {
            proposed @ Some(ProposedOutcome::File { .. }) => proposed,
            _ => return Err(invalid("No follow-up is proposed to confirm; give --parts-file.")),
        },
        Some(ProposedOutcome::Drop { reason }) if reason.trim().is_empty() => {
            match stored_outcome(conn, candidate_id)? {
                proposed @ Some(ProposedOutcome::Drop { .. }) => proposed,
                _ => return Err(invalid("No drop is proposed to confirm; give --drop-reason.")),
            }
        }
        Some(corrected) => {
            corrected.validate().map_err(|message| invalid(&message))?;
            Some(corrected.clone())
        }
    };
    if approved_to_file && matches!(&outcome, Some(ProposedOutcome::Drop { .. })) {
        return Err(invalid(
            "The repo owner already approved filing this work; split it with --follow-up file --parts-file so every follow-up fits one PR.",
        ));
    }
    if required || approved_to_file {
        match &outcome {
            None if required => {
                return Err(invalid(
                    "KEEP needs --follow-up file or --follow-up drop for work left out of an open PR.",
                ));
            }
            Some(ProposedOutcome::File { parts }) if parts.iter().any(|part| !part.fits_one_pr) => {
                return Err(invalid("Split it with --parts-file so every follow-up fits one PR."));
            }
            _ => {}
        }
    }
    Ok(outcome)
}

/// A one-line title for follow-up work described by `name`.
pub(crate) fn follow_up_title(name: &str) -> String {
    let line = name.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::workitems::truncate_chars(line.strip_prefix("Deferred: ").unwrap_or(&line), 100)
}

/// The outcome assumed when the worker proposed none: file the item as one
/// follow-up. The background coordinator confirms or corrects it.
pub(crate) fn default_outcome(summary: &str, reason: &str) -> ProposedOutcome {
    ProposedOutcome::File {
        parts: vec![FollowupPart {
            title: follow_up_title(summary),
            brief: format!("{}\n\nWhy it was left out: {}", summary.trim(), reason.trim()),
            fits_one_pr: true,
        }],
    }
}

/// The tasks that filing this suggestion would create, in order.
pub(crate) fn candidate_parts(conn: &Connection, candidate: &CandidateTask) -> Result<Vec<FollowupPart>> {
    Ok(match stored_outcome(conn, &candidate.id)? {
        Some(ProposedOutcome::File { parts }) if !parts.is_empty() => parts,
        _ => vec![FollowupPart {
            title: follow_up_title(&candidate.name),
            brief: candidate.description.clone(),
            fits_one_pr: true,
        }],
    })
}

/// A left-out item named by a review finding, which may have nothing saved.
pub(crate) struct LeftOutItem<'a> {
    pub work_item_id: &'a str,
    pub finding_id: &'a str,
    /// Stable id of the decision, keying a suggestion saved in order to file it.
    pub source_id: &'a str,
    pub title: &'a str,
    pub context: &'a str,
}

impl LeftOutItem<'_> {
    fn unsaved_name(&self) -> String {
        format!("Deferred: {}", follow_up_title(self.title))
    }

    fn unsaved_description(&self) -> String {
        format!(
            "**Review finding:** `{}`\n\n**Deferred:** {}\n\n{}",
            self.finding_id,
            self.title.trim(),
            self.context.trim()
        )
    }
}

/// Everything already recorded for one left-out item.
#[derive(Default)]
pub(crate) struct Backing {
    /// Follow-up tasks that exist and have not delivered yet.
    pub tasks: Vec<Task>,
    /// Saved suggestions still awaiting a decision.
    pub open: Vec<CandidateTask>,
    /// Closed suggestions; filing one reopens it first.
    pub closed: Vec<CandidateTask>,
    /// Delivered, or already covered, by work that needs nothing more.
    pub covered: bool,
    /// Unresolved recorded blockers.
    pub gaps: Vec<String>,
}

pub(crate) enum Recommendation {
    File,
    Drop(String),
}

impl Backing {
    /// The records behind saved work that no review finding names.
    pub(crate) fn for_candidate(conn: &Connection, candidate_id: &str) -> Result<Self> {
        let mut backing = Self::default();
        if let Some(candidate) = get_candidate_in_tx(conn, candidate_id)? {
            backing.add_candidate(conn, candidate, &mut HashSet::new())?;
        }
        Ok(backing)
    }

    pub(crate) fn for_finding(conn: &Connection, work_item_id: &str, finding_id: &str) -> Result<Self> {
        let evidence = conn
            .prepare(
                "SELECT evidence FROM pr_review_finding_dispositions
                 WHERE work_item_id = ?1 AND finding_id = ?2 ORDER BY created_at, id",
            )?
            .query_map(params![work_item_id, finding_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join("\n");
        let mut backing = Self::default();
        let mut seen = HashSet::new();
        let mut tasks = crate::finding_confirmation::linked_followups(conn, work_item_id, finding_id, &evidence)?;
        tasks.extend(crate::deferred_scope_tracking::covering_tasks(
            conn,
            work_item_id,
            finding_id,
        )?);
        for task in tasks {
            backing.add_task(conn, task, &mut seen)?;
        }
        for (candidate, _, _) in
            crate::finding_confirmation::linked_deferral_candidates(conn, work_item_id, finding_id, &evidence)?
        {
            backing.add_candidate(conn, candidate, &mut seen)?;
        }
        backing.gaps = crate::finding_confirmation::linked_origin_gaps(conn, work_item_id, finding_id, &evidence)?
            .into_iter()
            .filter(crate::finding_confirmation::is_tracked_origin_gap)
            .map(|gap| gap.id)
            .collect();
        Ok(backing)
    }

    /// Mark an item with nothing recorded as covered when filing it would only
    /// duplicate an open task, so no card claims it will file something.
    pub(crate) fn check_unsaved_duplicate(&mut self, conn: &Connection, item: &LeftOutItem<'_>) -> Result<()> {
        if self.covered || !(self.tasks.is_empty() && self.open.is_empty() && self.closed.is_empty()) {
            return Ok(());
        }
        let Some(origin) = query_task(conn, item.work_item_id)? else {
            return Ok(());
        };
        let root = crate::chain_helpers::chain_root(conn, item.work_item_id)?;
        let mut own_chain = HashSet::from([origin.id.clone(), root.clone()]);
        own_chain.extend(crate::chain_helpers::collect_chain_revision_ids_including_deleted(
            conn, &root,
        )?);
        self.covered = open_task_duplicate(
            conn,
            &origin.product_id,
            &item.unsaved_name(),
            &item.unsaved_description(),
            &own_chain,
        )?
        .is_some();
        Ok(())
    }

    fn add_task(&mut self, conn: &Connection, task: Task, seen: &mut HashSet<String>) -> Result<()> {
        if !seen.insert(task.id.clone()) || task.deleted_at.is_some() || task.status == TaskStatus::Archived {
            return Ok(());
        }
        if task.status == TaskStatus::Done || task.pr_url.is_some() {
            self.covered = true;
            return Ok(());
        }
        let declined: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM deferred_scope_reviews WHERE task_id = ?1
             AND (verdict = 'REJECT' OR (verdict = 'RAISE' AND owner_decision = 'NO')))",
            [&task.id],
            |row| row.get(0),
        )?;
        if !declined {
            self.tasks.push(task);
        }
        Ok(())
    }

    fn add_candidate(&mut self, conn: &Connection, candidate: CandidateTask, seen: &mut HashSet<String>) -> Result<()> {
        if let Some(task_id) = &candidate.accepted_task_id {
            if let Some(task) = query_task(conn, task_id)? {
                self.add_task(conn, task, seen)?;
            }
            return Ok(());
        }
        let duplicate_is_live = match &candidate.duplicate_task_id {
            Some(id) => query_task(conn, id)?
                .is_some_and(|task| task.deleted_at.is_none() && task.status != TaskStatus::Archived),
            None => false,
        };
        match candidate.closure_reason.as_deref() {
            Some("duplicate_task") if duplicate_is_live => self.covered = true,
            Some("duplicate_task") => self.closed.push(candidate),
            Some(_) => {}
            None if candidate.state == "rejected" => self.closed.push(candidate),
            None => self.open.push(candidate),
        }
        Ok(())
    }

    /// Ids of the records that filing this item keeps or creates work from.
    pub(crate) fn record_ids(&self) -> impl Iterator<Item = String> + '_ {
        self.tasks
            .iter()
            .map(|task| task.id.clone())
            .chain(self.open.iter().map(|candidate| candidate.id.clone()))
            .chain(self.gaps.iter().cloned())
    }

    /// The new tasks that choosing to file would create. Empty when existing
    /// work already covers the item, or nothing saved describes it.
    pub(crate) fn planned_parts(&self, conn: &Connection) -> Result<Vec<FollowupPart>> {
        let mut parts = Vec::new();
        if !self.tasks.is_empty() || self.covered {
            return Ok(parts);
        }
        if self.open.is_empty() {
            if let Some(candidate) = self.closed.first() {
                parts.extend(candidate_parts(conn, candidate)?);
            }
        } else {
            for candidate in &self.open {
                parts.extend(candidate_parts(conn, candidate)?);
            }
        }
        Ok(parts)
    }

    pub(crate) fn recommendation(&self, conn: &Connection) -> Result<Recommendation> {
        if !self.tasks.is_empty() || self.covered {
            return Ok(Recommendation::File);
        }
        if self.open.is_empty() {
            let declined = self.closed.iter().any(|candidate| candidate.state == "rejected");
            return Ok(if declined {
                Recommendation::Drop("it was declined earlier".to_owned())
            } else {
                Recommendation::File
            });
        }
        let mut reasons = Vec::new();
        for candidate in &self.open {
            match stored_outcome(conn, &candidate.id)? {
                Some(ProposedOutcome::Drop { reason }) => reasons.push(reason),
                _ => return Ok(Recommendation::File),
            }
        }
        Ok(Recommendation::Drop(reasons.join("; ")))
    }
}

/// Whether the engine filed `task` as a follow-up of this PR's own chain.
pub(crate) fn is_engine_follow_up(conn: &Connection, task: &Task, work_item_id: &str) -> Result<bool> {
    let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    Ok(task
        .created_via
        .starts_with(&format!("{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{root}:")))
}

/// Carry out "leave out and file a follow-up" for one finding. Safe to repeat:
/// an item already filed keeps its task.
pub(crate) fn apply_file_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    backing: &Backing,
    item: &LeftOutItem<'_>,
    actor: &str,
) -> Result<()> {
    if let Some(covering) = backing.tasks.first() {
        for task in &backing.tasks {
            if !task.autostart && is_engine_follow_up(tx, task, item.work_item_id)? {
                release_held_in_tx(pending, tx, &task.id, actor)?;
            }
        }
        for candidate in &backing.open {
            close_as_duplicate_in_tx(pending, tx, &candidate.id, &covering.id)?;
        }
    } else if !backing.open.is_empty() {
        for candidate in &backing.open {
            file_candidate_in_tx(pending, tx, &candidate.id, actor)?;
        }
    } else if !backing.covered {
        file_unsaved_in_tx(pending, tx, backing.closed.first(), item, actor)?;
    }
    Ok(())
}

fn file_unsaved_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    closed: Option<&CandidateTask>,
    item: &LeftOutItem<'_>,
    actor: &str,
) -> Result<()> {
    let candidate_id = match closed {
        Some(candidate) => candidate.id.clone(),
        None => {
            let source_key =
                crate::deferred_scope::deferral_candidate_source_key(item.source_id, Some(item.finding_id));
            let intake = CandidateIntake::builder()
                .source_key(source_key.clone())
                .work_item_id(item.work_item_id)
                .name(item.unsaved_name())
                .description(item.unsaved_description())
                .rationale(FILED_BY_ANSWER)
                .build();
            match intake_candidate_in_transaction(tx, &intake)? {
                CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id) => id,
                CandidateIntakeOutcome::PreviouslyRejected(id) => {
                    // Intake records no origin for a rejected match; without
                    // one the filed task would not wait for this PR.
                    add_origin_in_tx(tx, &id, &source_key, item.work_item_id)?;
                    id
                }
                CandidateIntakeOutcome::DuplicateTask(_) => return Ok(()),
            }
        }
    };
    file_saved_in_tx(pending, tx, &candidate_id, actor)
}

/// File a saved suggestion, reopening it first if it was closed since the
/// question was asked. Does nothing when live work already covers it.
pub(crate) fn file_saved_in_tx(
    pending: &mut PendingEvents,
    tx: &Connection,
    candidate_id: &str,
    actor: &str,
) -> Result<()> {
    let Some(candidate) = get_candidate_in_tx(tx, candidate_id)? else {
        return Ok(());
    };
    if candidate.accepted_task_id.is_some() {
        return Ok(());
    }
    if candidate.closure_reason.as_deref() == Some("duplicate_task")
        && let Some(task_id) = &candidate.duplicate_task_id
        && query_task(tx, task_id)?.is_some_and(|task| task.deleted_at.is_none() && task.status != TaskStatus::Archived)
    {
        return Ok(());
    }
    if candidate.state == "rejected" || candidate.closure_reason.is_some() {
        crate::candidate_decisions::reopen_candidate_in_transaction(pending, tx, candidate_id)?;
    }
    file_candidate_in_tx(pending, tx, candidate_id, actor)
}

pub(crate) fn add_origin_in_tx(
    conn: &Connection,
    candidate_id: &str,
    source_key: &str,
    work_item_id: &str,
) -> Result<()> {
    let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    conn.execute(
        "INSERT OR IGNORE INTO candidate_origins
         (candidate_id, source_key, work_item_id, chain_root_id, pr_url, rationale, created_at)
         VALUES (?1, ?2, ?3, ?4, (SELECT pr_url FROM tasks WHERE id = ?4), ?5, ?6)",
        params![
            candidate_id,
            source_key,
            work_item_id,
            root,
            FILED_BY_ANSWER,
            now_string()
        ],
    )?;
    Ok(())
}

/// Let a follow-up the engine filed and is still holding start on its own once
/// the originating PR merges.
fn release_held_in_tx(pending: &mut PendingEvents, tx: &Connection, task_id: &str, actor: &str) -> Result<()> {
    let now = now_string();
    let event_id: Option<String> = tx
        .query_row(
            "SELECT event_id FROM deferred_scope_reviews WHERE task_id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    tx.execute(
        "UPDATE deferred_scope_reviews SET verdict = 'START', reason = ?2, decided_at = ?3 WHERE task_id = ?1",
        params![task_id, FILED_BY_ANSWER, now],
    )?;
    if let Some(event_id) = event_id {
        tx.execute(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'left_out_follow_up_filed'
             WHERE gatekeeper_event_id = ?1 AND work_item_id = ?2 AND status IN ('open', 'pending_gatekeeper')",
            params![event_id, task_id],
        )?;
        tx.execute(
            "UPDATE gatekeeper_events
             SET state = 'resolved', disposition = 'superseded_by_operator',
                 decision_summary = ?3, resolved_at = ?2
             WHERE id = ?1 AND state IN ('queued', 'evaluating')",
            params![event_id, now, FILED_BY_ANSWER],
        )?;
    }
    crate::task_status_audit::execute(
        tx,
        "left_out_follow_up_filed",
        actor,
        "UPDATE tasks SET status = 'todo', autostart = 1, blocked_reason = NULL, blocked_detail = NULL,
         updated_at = ?2, last_status_actor = ?3 WHERE id = ?1",
        params![task_id, now, actor],
    )?;
    crate::dispatch_helpers::resolve_attention_kind_in_tx(
        tx,
        task_id,
        boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND,
    )?;
    crate::dep_helpers::maybe_engine_block_dependent(pending, tx, task_id, &now)?;
    stage_task_board_change(pending, tx, task_id)?;
    Ok(())
}

/// Carry out "leave out and drop it" for one finding. Records in `keep` back an
/// item that is being filed and are left alone.
pub(crate) fn apply_drop_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    backing: &Backing,
    work_item_id: &str,
    keep: &HashSet<String>,
    attribution: WriteAttribution<'_>,
) -> Result<()> {
    for id in backing.record_ids().filter(|id| !keep.contains(id)) {
        if get_candidate_in_tx(tx, &id)?.is_some() {
            drop_candidate_in_tx(pending, tx, &id, attribution.actor)?;
            continue;
        }
        crate::finding_confirmation::retire_rejected_deferral_record_in_tx(
            db,
            pending,
            tx,
            work_item_id,
            &id,
            drop_reason(attribution.actor),
            attribution,
        )?;
    }
    for candidate in backing.open.iter().chain(&backing.closed) {
        tx.execute(
            "UPDATE candidate_tasks SET owner_final = 1 WHERE id = ?1 AND state = 'rejected'",
            [&candidate.id],
        )?;
    }
    crate::deferred_scope_tracking::refresh_notice(tx, work_item_id)?;
    Ok(())
}

pub(crate) fn drop_candidate_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    id: &str,
    actor: &str,
) -> Result<()> {
    crate::candidate_review::reject_candidate_in_transaction(
        pending,
        conn,
        id,
        drop_reason(actor),
        "left_out_work_dropped",
    )?;
    conn.execute(
        "UPDATE candidate_tasks SET owner_final = 1 WHERE id = ?1 AND state = 'rejected'",
        [id],
    )?;
    Ok(())
}

/// The findings of one card answered with a leave-out choice.
pub(crate) struct FindingAnswers<'a> {
    pub task: &'a Task,
    pub question_id: &'a str,
    pub filed: &'a [&'a OperatorChoiceItem],
    pub dropped: &'a [&'a OperatorChoiceItem],
    pub attribution: WriteAttribution<'a>,
}

/// File or drop the work behind each finding answered with one of the two
/// leave-out choices. Filed items go first, so work they share with a dropped
/// item is kept.
pub(crate) fn apply_answers_in_tx(
    db: &WorkDb,
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    answers: FindingAnswers<'_>,
) -> Result<()> {
    let FindingAnswers {
        task,
        question_id,
        filed,
        dropped,
        attribution,
    } = answers;
    let mut keep = HashSet::new();
    for item in filed {
        let backing = Backing::for_finding(tx, &task.id, &item.id)?;
        keep.extend(backing.record_ids());
        let context = crate::left_out_work::item_context(item);
        let left_out = LeftOutItem {
            work_item_id: &task.id,
            finding_id: &item.id,
            source_id: question_id,
            title: &item.label,
            context: &context,
        };
        apply_file_in_tx(pending, tx, &backing, &left_out, attribution.actor)?;
        keep.extend(Backing::for_finding(tx, &task.id, &item.id)?.record_ids());
    }
    for item in dropped {
        let backing = Backing::for_finding(tx, &task.id, &item.id)?;
        apply_drop_in_tx(db, pending, tx, &backing, &task.id, &keep, attribution)?;
    }
    Ok(())
}

// ---- The card ----

const BULK_FILE_ALL: &str = "File all";
const BULK_DROP_ALL: &str = "Drop all";
const EXPLANATION: &str = "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
const SINGLE_ITEM_EXPLANATION: &str = "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.";
/// The `detail` of an item for work the worker proposed to leave out. Items for
/// rejected findings carry their own.
pub(crate) const SCOPE_ITEM_DETAIL: &str = "Proposed as deferred scope.";

fn choices() -> Vec<String> {
    [LEFT_OUT_FILE, LEFT_OUT_DROP, SCOPE_FIX].map(str::to_owned).to_vec()
}

/// Bulk actions only make sense with more than one item; a single item's own
/// choices are enough.
fn bulk_labels_for(item_count: usize) -> Vec<String> {
    if item_count <= 1 {
        return Vec::new();
    }
    [BULK_FILE_ALL, BULK_DROP_ALL, SCOPE_BULK_FIX_ALL]
        .map(str::to_owned)
        .to_vec()
}

fn explanation_for(item_count: usize) -> String {
    if item_count == 1 {
        SINGLE_ITEM_EXPLANATION.to_owned()
    } else {
        EXPLANATION.to_owned()
    }
}

pub(crate) fn is_left_out_choices(offered: &[String]) -> bool {
    offered.len() == 3 && choices().iter().all(|label| offered.contains(label))
}

pub(crate) fn is_left_out_card(answer_type: &OperatorAnswerType) -> bool {
    matches!(answer_type, OperatorAnswerType::PerItemChoice { choices, .. } if is_left_out_choices(choices))
}

/// A bare offered choice on a left-out card answers every item with it. One
/// item carries no bulk labels for `canonical_answer` to fold against, so the
/// left-out path resolves it here.
pub(crate) fn canonicalize_answer(answer_type: &OperatorAnswerType, answer: OperatorAnswer) -> OperatorAnswer {
    if let (OperatorAnswerType::PerItemChoice { items, choices, .. }, OperatorAnswer::MultipleChoice { value }) =
        (answer_type, &answer)
        && is_left_out_choices(choices)
        && choices.contains(value)
    {
        return OperatorAnswer::PerItemChoice {
            choices: items.iter().map(|item| (item.id.clone(), value.clone())).collect(),
        };
    }
    answer
}

/// Bring an open left-out card stored before the one-item wording change up to
/// the current bulk-label and intro rule when it is read or answered.
///
/// Replaces a known stock intro (singular or plural) and keeps any prefix, so
/// a card-level `The original brief required this: …` notice survives.
pub(crate) fn normalize_card(answer_type: &mut OperatorAnswerType, explanation: &mut String) {
    let OperatorAnswerType::PerItemChoice {
        items,
        choices,
        bulk_labels,
        ..
    } = answer_type
    else {
        return;
    };
    if !is_left_out_choices(choices) {
        return;
    }
    let item_count = items.len();
    *bulk_labels = bulk_labels_for(item_count);
    *explanation = replace_stock_intro(explanation, item_count);
}

fn replace_stock_intro(explanation: &str, item_count: usize) -> String {
    let intro = explanation_for(item_count);
    for stock in [SINGLE_ITEM_EXPLANATION, EXPLANATION] {
        if let Some(prefix) = explanation.strip_suffix(stock) {
            return format!("{prefix}{intro}");
        }
    }
    intro
}

/// What a card item says about the work, for the brief of whatever is filed.
pub(crate) fn item_context(item: &OperatorChoiceItem) -> String {
    [item.summary.as_deref(), item.evidence.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Turn a newly built accept-or-fix card into the three-choice card. Never
/// applied to a stored card.
pub(crate) fn offer_outcomes(conn: &Connection, mut question: OperatorQuestion) -> Result<OperatorQuestion> {
    if !enabled(conn)? || !is_per_item_scope_decision(&question.answer_type) {
        return Ok(question);
    }
    if let OperatorAnswerType::PerItemChoice {
        items,
        choices: offered,
        bulk_labels,
        ..
    } = &mut question.answer_type
    {
        *offered = choices();
        let item_count = items.len();
        *bulk_labels = bulk_labels_for(item_count);
        for item in items {
            item.recommended_choice = None;
        }
        question.explanation = explanation_for(item_count);
    }
    Ok(question)
}

/// Where the item being described appears.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Card {
    /// A card raised for review findings on the item that asked.
    Finding,
    /// A card for saved work that no finding covers.
    Leftover,
}

/// What each choice on one item does, and which one is proposed.
struct Described {
    file: String,
    drop: String,
    fix: String,
    recommendation: String,
    recommended: &'static str,
}

/// State on each finding item what its three choices do.
pub(crate) fn decorate_finding_items(
    conn: &Connection,
    work_item_id: &str,
    items: &mut [OperatorChoiceItem],
) -> Result<()> {
    for item in items {
        let mut backing = Backing::for_finding(conn, work_item_id, &item.id)?;
        backing.check_unsaved_duplicate(
            conn,
            &LeftOutItem {
                work_item_id,
                finding_id: &item.id,
                source_id: "card",
                title: &item.label,
                context: &item_context(item),
            },
        )?;
        let described = describe(conn, work_item_id, item, &backing, Card::Finding)?;
        apply(item, described);
    }
    Ok(())
}

/// State on each saved item what its three choices do.
pub(crate) fn decorate_leftover_items(
    conn: &Connection,
    work_item_id: &str,
    items: &mut [OperatorChoiceItem],
) -> Result<()> {
    for item in items {
        let backing = Backing::for_candidate(conn, &item.id)?;
        let described = describe(conn, work_item_id, item, &backing, Card::Leftover)?;
        apply(item, described);
    }
    Ok(())
}

fn apply(item: &mut OperatorChoiceItem, described: Described) {
    let status = item
        .scope_deferral
        .get_or_insert_with(|| Box::new(ScopeDeferralStatus::builder().confirm_effect("").build()));
    status.confirm_effect = described.file.clone();
    status.reject_effect = None;
    status.choice_effects = vec![described.file, described.drop, described.fix];
    item.recommendation = Some(described.recommendation);
    item.recommended_choice = Some(described.recommended.to_owned());
}

fn shown(text: &str) -> String {
    display_worker_evidence(text).unwrap_or_else(|| "the follow-up".to_owned())
}

fn quoted(tasks: &[&Task]) -> String {
    tasks
        .iter()
        .map(|task| format!("\"{}\"", shown(&task.name)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn plural<T>(items: &[T]) -> &'static str {
    if items.len() == 1 { "" } else { "s" }
}

fn describe(
    conn: &Connection,
    work_item_id: &str,
    item: &OperatorChoiceItem,
    backing: &Backing,
    card: Card,
) -> Result<Described> {
    let waits = !crate::dep_helpers::unfinished_origin_dependency(conn, work_item_id)?.is_empty();
    let rejection = card == Card::Finding && item.detail.as_deref() != Some(SCOPE_ITEM_DETAIL);
    let mut ours: Vec<&Task> = Vec::new();
    let mut separate: Vec<&Task> = Vec::new();
    for task in &backing.tasks {
        if is_engine_follow_up(conn, task, work_item_id)? {
            ours.push(task);
        } else {
            separate.push(task);
        }
    }
    let nothing_recorded =
        backing.tasks.is_empty() && backing.open.is_empty() && backing.closed.is_empty() && !backing.covered;

    let file = file_effect(conn, item, backing, waits, rejection, &separate)?;

    let drop = match (ours.as_slice(), separate.as_slice()) {
        ([], []) if rejection && nothing_recorded => "Confirms the change is not needed. Nothing is filed.".to_owned(),
        ([], []) if !backing.gaps.is_empty() => {
            "Drops this work and closes the recorded blocker. Nothing is filed.".to_owned()
        }
        ([], []) if backing.covered => {
            "Records that this is not wanted. Work already done or under way elsewhere is not changed.".to_owned()
        }
        ([], []) => "Drops this work and records your decision. Nothing is filed.".to_owned(),
        (ours, []) => format!(
            "Drops this work and archives the follow-up{} {}.",
            plural(ours),
            quoted(ours)
        ),
        ([], separate) => format!(
            "{} {} and stays open. Nothing new is filed.",
            quoted(separate),
            if separate.len() == 1 {
                "is a separate task"
            } else {
                "are separate tasks"
            }
        ),
        (ours, separate) => format!(
            "Drops this work and archives the follow-up{} {}. {} stays open.",
            plural(ours),
            quoted(ours),
            quoted(separate)
        ),
    };

    let here = if rejection {
        "make the change here"
    } else {
        "do it here"
    };
    let fix = match card {
        Card::Leftover if !waits => "This PR has already merged, so it can no longer be done here.".to_owned(),
        Card::Leftover => "Starts a revision of this PR to do it here. No follow-up is filed.".to_owned(),
        Card::Finding if !ours.is_empty() => format!(
            "Resumes work on this PR to {here}, and archives the follow-up{} {}.",
            plural(&ours),
            quoted(&ours)
        ),
        Card::Finding if !separate.is_empty() => {
            format!("Resumes work on this PR to {here}. {} stays open.", quoted(&separate))
        }
        Card::Finding => format!("Resumes work on this PR to {here}. No follow-up is filed."),
    };

    let (recommendation, recommended) = if rejection && nothing_recorded {
        let why = item.detail.as_deref().unwrap_or_default();
        (format!("Proposed: drop it. {why}"), LEFT_OUT_DROP)
    } else {
        match backing.recommendation(conn)? {
            Recommendation::Drop(reason) => (format!("Proposed: drop it — {}", shown(&reason)), LEFT_OUT_DROP),
            Recommendation::File if backing.covered && backing.tasks.is_empty() => {
                ("Already covered by another task.".to_owned(), LEFT_OUT_FILE)
            }
            Recommendation::File => ("Proposed: file a follow-up.".to_owned(), LEFT_OUT_FILE),
        }
    };

    Ok(Described {
        file,
        drop,
        fix,
        recommendation,
        recommended,
    })
}

/// What "leave out and file a follow-up" does, naming the work.
fn file_effect(
    conn: &Connection,
    item: &OperatorChoiceItem,
    backing: &Backing,
    waits: bool,
    rejection: bool,
    separate: &[&Task],
) -> Result<String> {
    if !backing.tasks.is_empty() {
        let tasks: Vec<&Task> = backing.tasks.iter().collect();
        let mut effect = format!(
            "Keeps the existing follow-up{} {}; no new task is filed.",
            plural(&tasks),
            quoted(&tasks)
        );
        if separate.iter().any(|task| !task.autostart) {
            effect.push_str(" It stays in the backlog until someone starts it.");
        } else if separate.is_empty() {
            effect.push_str(if waits {
                " It starts on its own after this PR merges."
            } else {
                " It starts on its own."
            });
        }
        return Ok(effect);
    }
    if backing.covered {
        return Ok("Already covered by another task; nothing new is filed.".to_owned());
    }
    let mut parts = backing.planned_parts(conn)?;
    let mut covered = Vec::new();
    for candidate in backing.open.iter().chain(&backing.closed) {
        for part in candidate_parts(conn, candidate)? {
            if let Some(id) = crate::left_out_filing::part_duplicate(conn, candidate, &part)? {
                if let Some(task) = query_task(conn, &id)? {
                    covered.push(format!("\"{}\"", shown(&task.name)));
                }
                parts.retain(|planned| planned != &part);
            }
        }
    }
    if parts.is_empty() && !covered.is_empty() {
        return Ok(format!(
            "Already covered by {}; nothing new is filed.",
            covered.join(", ")
        ));
    }
    if parts.is_empty() {
        parts.push(FollowupPart {
            title: follow_up_title(&item.label),
            brief: String::new(),
            fits_one_pr: true,
        });
    }
    let later = if rejection { " to make this change later" } else { "" };
    let mut effect = match parts.as_slice() {
        [only] if waits => format!(
            "Files \"{}\" now{later}. It waits for this PR to merge, then starts on its own.",
            shown(&only.title)
        ),
        [only] => format!("Files \"{}\" now{later} and starts it.", shown(&only.title)),
        several => {
            let names = several
                .iter()
                .map(|part| format!("\"{}\"", shown(&part.title)))
                .collect::<Vec<_>>()
                .join(", then ");
            let first = if waits {
                "The first waits for this PR to merge"
            } else {
                "The first starts now"
            };
            format!(
                "Files {} follow-ups now: {names}. {first}; each later one waits for the one before it.",
                several.len()
            )
        }
    };
    if parts.iter().any(|part| !part.fits_one_pr) {
        effect.push_str(" Oversized parts are filed as project design seeds that must split the work into single-PR tasks before implementation.");
    }
    if !covered.is_empty() {
        effect.push_str(&format!(
            " Already covered by {}; the next part waits for its covering task.",
            covered.join(", ")
        ));
    }
    if !backing.gaps.is_empty() {
        effect.push_str(" The recorded blocker stays open.");
    }
    Ok(effect)
}

fn has_open_question(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM operator_questions
         WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper'))",
        [work_item_id],
        |row| row.get(0),
    )?)
}

/// Saved `later` work of this PR chain that nothing has asked about yet.
/// Suggestions saved without a proposed outcome are older and are left alone.
fn uncovered_leftovers(conn: &Connection, root: &str) -> Result<Vec<CandidateTask>> {
    let rows = conn
        .prepare(
            "SELECT c.id, o.source_key, o.work_item_id
             FROM candidate_tasks c JOIN candidate_origins o ON o.candidate_id = c.id
             WHERE o.chain_root_id = ?1 AND c.proposed_outcome IS NOT NULL
               AND c.state IN ('unreviewed', 'kept') AND c.closure_reason IS NULL
               AND c.accepted_task_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM operator_questions q
                               WHERE q.status IN ('open', 'pending_gatekeeper')
                                 AND instr(q.question_json, c.id) > 0)
             ORDER BY c.created_at, c.id",
        )?
        .query_map([root], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut ids = Vec::new();
    let mut on_finding_cards = HashSet::new();
    for (candidate_id, source_key, work_item_id) in rows {
        if !crate::deferred_scope::is_deferral_candidate_source_key(&source_key) {
            continue;
        }
        if let Some((_, Some(finding_id))) = crate::deferred_scope::deferral_source_proposal_and_finding(&source_key) {
            let asked: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM pr_review_finding_dispositions
                 WHERE work_item_id = ?1 AND finding_id = ?2 AND triggered_confirmation = 1)",
                params![work_item_id, finding_id],
                |row| row.get(0),
            )?;
            if asked {
                on_finding_cards.insert(candidate_id.clone());
            }
        }
        if !ids.contains(&candidate_id) {
            ids.push(candidate_id);
        }
    }
    let mut leftovers = Vec::new();
    for id in ids.iter().filter(|id| !on_finding_cards.contains(*id)) {
        if let Some(candidate) = get_candidate_in_tx(conn, id)? {
            leftovers.push(candidate);
        }
    }
    Ok(leftovers)
}

/// Ask on the originating item about saved `later` work that no question
/// covers, once that item has a PR. Call inside the transaction that delivers
/// the PR or closes a blocking question. Does nothing while another question is
/// open; answering that one calls this again.
pub(crate) fn raise_leftover_in_tx(
    pending: &mut PendingEvents,
    conn: &Connection,
    work_item_id: &str,
    now: &str,
) -> Result<()> {
    if !enabled(conn)? {
        return Ok(());
    }
    crate::left_out_filing::file_ready_in_tx(conn, pending)?;
    let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let Some(task) = query_task(conn, &root)? else {
        return Ok(());
    };
    let Some(pr_url) = task.pr_url.as_deref() else {
        return Ok(());
    };
    if task.deleted_at.is_some() || task.status == TaskStatus::Archived || has_open_question(conn, &root)? {
        return Ok(());
    }
    let mut leftovers = Vec::new();
    for candidate in uncovered_leftovers(conn, &root)? {
        if !crate::left_out_filing::has_approval(conn, &candidate.id)? {
            leftovers.push(candidate);
        }
    }
    if leftovers.is_empty() {
        return Ok(());
    }
    let mut items = Vec::new();
    for candidate in &leftovers {
        let mut item = OperatorChoiceItem::plain(&candidate.id, shown(&follow_up_title(&candidate.name)));
        item.summary =
            display_worker_evidence(&candidate.rationale).map(|reason| format!("Left out because: {reason}"));
        item.detail = Some(SCOPE_ITEM_DETAIL.to_owned());
        items.push(item);
    }
    decorate_leftover_items(conn, &root, &mut items)?;
    let number = pr_url.rsplit('/').next().and_then(|part| part.parse::<u64>().ok());
    let text = match number {
        Some(number) => format!("What happens to the work left out of #{number}?"),
        None => "What happens to the work left out of this PR?".to_owned(),
    };
    let item_count = items.len();
    let question = OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::PerItemChoice {
            bulk_labels: bulk_labels_for(item_count),
            items,
            choices: choices(),
            subject: resolve_question_subject(conn, &root)?,
        },
        explanation: explanation_for(item_count),
    };
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, question_kind)
         VALUES (?1, ?2, NULL, NULL, ?3, 'open', ?4, ?5)",
        params![
            next_id("oq"),
            root,
            serde_json::to_string(&question)?,
            now,
            QUESTION_KIND_ORIGIN_GAP
        ],
    )?;
    stage_task_board_change(pending, conn, &root)?;
    Ok(())
}

/// Whether `question_id` is a card raised by [`raise_leftover_in_tx`].
pub(crate) fn is_leftover_question(conn: &Connection, question_id: &str) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT q.question_json FROM operator_questions q
             WHERE q.id = ?1 AND q.question_kind = ?2
               AND NOT EXISTS (SELECT 1 FROM origin_gaps g WHERE g.question_id = q.id)",
            params![question_id, QUESTION_KIND_ORIGIN_GAP],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.is_some_and(|raw| {
        serde_json::from_str::<OperatorQuestion>(&raw).is_ok_and(|q| is_left_out_card(&q.answer_type))
    }))
}

/// Whether left-out work blocks a requested merge, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOutMergeState {
    /// No left-out work is holding the merge.
    Clear,
    /// At least one left-out item still needs an owner decision.
    NeedsDecision,
    /// Every remaining left-out item has an approved filing waiting on a split review.
    AwaitingSplit,
}

impl LeftOutMergeState {
    pub fn refusal_message(self) -> Option<&'static str> {
        match self {
            Self::Clear => None,
            Self::NeedsDecision => Some("Decide what happens to the work left out of this PR before merging."),
            Self::AwaitingSplit => {
                Some("An approved follow-up for the work left out of this PR is waiting to be split before merging.")
            }
        }
    }
}

/// Whether this item's PR still has left-out work holding the merge, and why.
pub(crate) fn merge_hold_state(conn: &Connection, work_item_id: &str) -> Result<LeftOutMergeState> {
    if !enabled(conn)? {
        return Ok(LeftOutMergeState::Clear);
    }
    let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let open = conn
        .prepare(
            "SELECT id FROM operator_questions WHERE work_item_id = ?1 AND status = 'open' AND question_kind = ?2",
        )?
        .query_map(params![root, QUESTION_KIND_ORIGIN_GAP], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in open {
        if is_leftover_question(conn, &id)? {
            return Ok(LeftOutMergeState::NeedsDecision);
        }
    }
    let leftovers = uncovered_leftovers(conn, &root)?;
    if leftovers.is_empty() {
        return Ok(LeftOutMergeState::Clear);
    }
    for candidate in &leftovers {
        if !crate::left_out_filing::has_approval(conn, &candidate.id)? {
            return Ok(LeftOutMergeState::NeedsDecision);
        }
    }
    Ok(LeftOutMergeState::AwaitingSplit)
}

/// Whether this item's PR still has left-out work nobody has decided.
pub(crate) fn holds_merge(conn: &Connection, work_item_id: &str) -> Result<bool> {
    Ok(merge_hold_state(conn, work_item_id)? != LeftOutMergeState::Clear)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Called before a requested merge: raise the card if it is missing, then
    /// say whether left-out work still holds the merge and why.
    pub fn check_left_out_work_before_merge(&self, work_item_id: &str) -> Result<LeftOutMergeState> {
        let mut pending = PendingEvents::new();
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        raise_leftover_in_tx(&mut pending, &tx, work_item_id, &now_string())?;
        let state = merge_hold_state(&tx, work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(state)
    }
}

/// Apply the owner's answer to a leftover card. Filing and dropping change only
/// work records; "Fix in this PR" starts one revision for all such items.
pub(crate) fn answer_in_tx(
    pending: &mut PendingEvents,
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionRecord,
    ctx: &ItemAnswerContext<'_>,
) -> Result<ItemAnswerEffect> {
    let OperatorAnswer::PerItemChoice { choices: selected } = ctx.chosen else {
        bail!("a left-out work card is answered per item");
    };
    let OperatorAnswerType::PerItemChoice { items, .. } = &question.question.answer_type else {
        bail!("a left-out work card has one choice per item");
    };
    let merged = task.status == TaskStatus::Done;
    if merged && selected.values().any(|choice| choice == SCOPE_FIX) {
        return Err(boss_protocol::OperatorQuestionError::ValidationFailed {
            message: "This PR has already merged, so the work can only be filed or dropped.".to_owned(),
        }
        .into());
    }
    let mut decisions = String::new();
    let mut fixes = Vec::new();
    for item in items {
        let Some(choice) = selected.get(&item.id) else {
            continue;
        };
        match choice.as_str() {
            LEFT_OUT_FILE => file_saved_in_tx(pending, tx, &item.id, ctx.actor)?,
            LEFT_OUT_DROP => {
                drop_candidate_in_tx(pending, tx, &item.id, ctx.actor)?;
            }
            SCOPE_FIX => {
                let brief = get_candidate_in_tx(tx, &item.id)?
                    .map(|candidate| candidate.description)
                    .unwrap_or_else(|| item_context(item));
                fixes.push(format!(
                    "- **{}**\n  {}",
                    item.label,
                    brief.trim().replace('\n', "\n  ")
                ));
                crate::candidate_review::retire_candidate_review_in_transaction(
                    pending,
                    tx,
                    &item.id,
                    &task.id,
                    "It is being done in this PR.",
                )?;
            }
            other => bail!("unknown choice for left-out work: {other}"),
        }
        decisions.push_str(&format!("- {}: {choice}\n", item.label));
    }

    let mut effect = ItemAnswerEffect::default();
    if !fixes.is_empty() {
        let brief = format!(
            "The repo owner chose **{SCOPE_FIX}** for work this PR had left out. Do all of it in this pull request under the same checks and limits:\n\n{}",
            fixes.join("\n")
        );
        let revision = crate::revision_helpers::assert_parent_revisable_and_insert_as_actor_with_provenance(
            pending,
            tx,
            CreateRevisionInput::builder()
                .parent_task_id(task.id.clone())
                .name(format!(
                    "Finish left-out work: {}",
                    crate::workitems::truncate_chars(task.name.trim(), 80)
                ))
                .description(brief)
                .autostart(!ctx.suppress_start)
                .created_via(format!("left-out-fix:{}", question.question.id))
                .maybe_effort_level(task.effort_level)
                .build(),
            ctx.pr_checker,
            ctx.actor,
            ctx.provenance,
            CreationTrigger::DeferredScope {
                origin_work_item_id: task.id.clone(),
                proposal_id: None,
            },
        )?;
        stage_task_board_change(pending, tx, &revision.id)?;
        effect.minted_execution = !ctx.suppress_start;
        effect.touched_work_item_ids.push(revision.id);
    }

    let record = format!(
        "\n\n---\n\n## Recorded answer ({})\n\n**{}**\n\n{decisions}\nAnswered by {}. Dropped work is not to be raised again. Filed work is tracked separately.\n",
        boss_engine_utils::iso8601::format_epoch_iso8601(ctx.answered_at.timestamp()),
        question.question.text,
        ctx.actor,
    );
    tx.execute(
        "UPDATE tasks SET description = description || ?2, updated_at = ?3 WHERE id = ?1",
        params![task.id, record, ctx.now],
    )?;
    stage_task_board_change(pending, tx, &task.id)?;
    effect.touched_work_item_ids.push(task.id.clone());
    crate::deferred_scope_tracking::refresh_notice(tx, &task.id)?;
    crate::origin_gaps::fill_free_question_slot(tx, &task.id, ctx.now)?;
    Ok(effect)
}
