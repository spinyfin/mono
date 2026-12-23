use std::collections::HashMap;

use crate::*;
use boss_protocol::{
    AiReviewBadge, AiReviewLastReview, AiReviewSeverityCounts, NonBlockingFindingRouteAction,
    NonBlockingReviewRoutingSummary, ReviewStage,
};

/// What an id list handed to the review queries names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewKey {
    /// Board cards: the query walks each card's revision chain up to its PR
    /// owner (the first non-revision ancestor) and keys the result by card.
    Card,
    /// PR owners already resolved by the caller (non-revision rows): no
    /// ancestor walk, result keyed by owner. A revision id yields nothing.
    Owner,
}

/// The current-head verdict of one PR owner, before the per-card self-link
/// filter: a revision never links to itself as its own findings revision.
#[derive(Clone, Debug, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CurrentHeadReview {
    pub gate_outcome: Option<String>,
    /// The verdict-derived state. When [`Self::due_dependent`] is set this is
    /// a placeholder; read [`Self::state_when`].
    pub state: &'static str,
    pub findings_revision_id: Option<String>,
    /// Number of findings recorded on this head's verdict, when a verdict row exists.
    pub findings_count: Option<i64>,
    /// True when the recorded verdict still owes a findings revision that has
    /// not been written yet (legacy unbatched `completed_with_findings` with
    /// `revision_warranted = 1` and `revision_task_id IS NULL`). Modern batched
    /// verdicts (`batch_id IS NOT NULL`) materialize their revision before
    /// inserting the verdict row, so a missing `revision_task_id` there means
    /// the review finished and decided no revision is needed.
    pub revision_owed: bool,
    /// Number of unanswered scope-decision findings whose decision chore still
    /// has an open operator question in Needs Attention. Computed inside
    /// `current_heads_sql` only when `completed_with_findings` has no revision,
    /// avoiding any extra SQL statement on the wait-classification path.
    pub open_scope_decision_count: i64,
    /// No verdict settles the head, so its state depends on whether a review
    /// is still due. That is volatile (attention items, batches, parking and a
    /// time window — none of them versioned by the board review cache), so it
    /// is resolved per pass by [`fetch_review_due`], never cached.
    pub due_dependent: bool,
}

impl CurrentHeadReview {
    /// The state this head shows given whether a review is still due.
    pub fn state_when(&self, review_due: bool) -> &'static str {
        match (self.due_dependent, review_due) {
            (false, _) => self.state,
            (true, true) => AI_REVIEW_STATE_NOT_REVIEWED,
            (true, false) => AI_REVIEW_STATE_REVIEW_NOT_REQUIRED,
        }
    }
}

/// The verdict-derived review projection of one PR owner, shared by every
/// card of its revision family. `current_head` is `None` for an owner with
/// no bound PR; `history` is `None` when the caller did not need badges.
#[derive(Clone, Debug)]
pub struct OwnerReview {
    pub current_head: Option<CurrentHeadReview>,
    pub history: Option<ReviewBadgeHistory>,
}

/// Resolve against the observed PR head, across legacy revision-owned and
/// modern cycle-root verdicts, including whether a review is still due. Used
/// where no cache is involved; see [`fetch_verdict_heads`] and
/// [`fetch_review_due`] for the two halves the cached board reads separately.
///
/// Only owners with a bound PR produce an entry.
pub(crate) fn fetch_current_heads(
    conn: &Connection,
    ids: &[String],
    key: ReviewKey,
) -> Result<HashMap<String, CurrentHeadReview>> {
    let mut heads = fetch_verdict_heads(conn, ids, key)?;
    let dependent: Vec<String> = heads
        .iter()
        .filter(|(_, head)| head.due_dependent)
        .map(|(id, _)| id.clone())
        .collect();
    let due = fetch_review_due(conn, &dependent, key)?;
    for (id, head) in &mut heads {
        if head.due_dependent {
            head.state = head.state_when(due.contains(id));
            head.due_dependent = false;
        }
    }
    Ok(heads)
}

/// The verdict-derived half of the current-head projection. Every input is
/// versioned by the board review cache epoch, so the result may be cached.
///
/// A findings verdict whose findings revision has delivered without moving the
/// head the verdict reviewed (it edited the PR title/body, or justified no
/// change) no longer counts as unresolved: nothing will ever re-review that
/// unchanged head, so the badge would otherwise stay orange forever. Both that
/// case and explicit skip verdicts (`skipped_noop`, `skipped_cycle_cap`) are
/// `due_dependent`, yielding `not_reviewed` whenever a review is still due at
/// the head (for example an open deferred-admission marker, live batch, or
/// readmission) and `review_not_required` otherwise. A newer informative
/// verdict for the same head still wins because it is selected before this
/// check.
pub(crate) fn fetch_verdict_heads(
    conn: &Connection,
    ids: &[String],
    key: ReviewKey,
) -> Result<HashMap<String, CurrentHeadReview>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = (1..=ids.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let sql = current_heads_sql(&placeholders, key);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<bool>>(9)?,
            row.get::<_, i64>(10)?,
        ))
    })?;
    let mut result = HashMap::new();
    for row in rows {
        let (
            id,
            outcome,
            revision,
            ci,
            mergeable,
            pending_work,
            revision_delivered_unmoved,
            findings_count,
            batch_id,
            revision_warranted,
            open_scope_decision_count,
        ) = row?;
        let mut due_dependent = false;
        let revision_owed = outcome.as_deref() == Some(REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS)
            && !revision_delivered_unmoved
            && revision.is_none()
            && batch_id.is_none()
            && revision_warranted.unwrap_or(false);
        let (state, findings_revision_id) = match outcome.as_deref() {
            Some(REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS) if revision_delivered_unmoved => {
                due_dependent = true;
                (AI_REVIEW_STATE_REVIEW_NOT_REQUIRED, None)
            }
            Some(REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS | REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED) => {
                (AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS, revision)
            }
            Some(REVIEW_GATE_OUTCOME_COMPLETED_CLEAN | REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN) => {
                let state =
                    if pending_work || ci.as_deref() != Some("success") || mergeable.as_deref() != Some("mergeable") {
                        AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
                    } else {
                        AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
                    };
                (state, None)
            }
            Some(REVIEW_GATE_OUTCOME_SKIPPED_NOOP | REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP) => {
                due_dependent = true;
                (AI_REVIEW_STATE_REVIEW_NOT_REQUIRED, None)
            }
            _ => {
                due_dependent = true;
                (AI_REVIEW_STATE_NOT_REVIEWED, None)
            }
        };
        result.insert(
            id,
            CurrentHeadReview::builder()
                .maybe_gate_outcome(outcome)
                .state(state)
                .maybe_findings_revision_id(findings_revision_id)
                .maybe_findings_count(findings_count)
                .revision_owed(revision_owed)
                .open_scope_decision_count(open_scope_decision_count)
                .due_dependent(due_dependent)
                .build(),
        );
    }
    Ok(result)
}

/// Owners (or cards, for [`ReviewKey::Card`]) whose current head still has a
/// review due: one running, queued or admitted, one the engine will recover or
/// re-admit, or the head not yet known. Read live on every pass because its
/// inputs are not versioned by the board review cache.
pub(crate) fn fetch_review_due(
    conn: &Connection,
    ids: &[String],
    key: ReviewKey,
) -> Result<std::collections::HashSet<String>> {
    if ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let placeholders = (1..=ids.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let sql = review_due_heads_sql(&placeholders, key);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Keep historical evidence separate from current-head state: delivering a
/// revision does not prove its fix has been reviewed. Fetch the whole id
/// list in one query, including legacy revision-owned verdicts.
pub(crate) fn fetch_badge_histories(
    conn: &Connection,
    ids: &[String],
    key: ReviewKey,
) -> Result<HashMap<String, ReviewBadgeHistory>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = (1..=ids.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let sql = badge_histories_sql(&placeholders, key);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| {
        Ok((
            row.get::<_, String>(0)?,
            ReviewBadgeHistory {
                verdict_id: row.get(13)?,
                findings_revision_id: row.get(9)?,
                verdict_payload: row.get(10)?,
                revision_description: row.get(11)?,
                head: row.get(1)?,
                reviewed_sha: row.get(2)?,
                verdict: row
                    .get::<_, Option<String>>(4)?
                    .map(|outcome| Ok::<_, rusqlite::Error>((outcome, row.get::<_, String>(3)?, row.get::<_, i64>(5)?)))
                    .transpose()?,
                revision: row
                    .get::<_, Option<String>>(6)?
                    .map(|name| Ok::<_, rusqlite::Error>((name, row.get::<_, String>(7)?, row.get::<_, bool>(8)?)))
                    .transpose()?,
                failed_to_start: None,
                current_outcome: row.get(12)?,
                driver_wait: None,
                driver_events: None,
                non_blocking_routing: None,
            },
        ))
    })?;
    let mut history = rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?;
    for (card, failed_to_start) in failed_to_start_badges(conn, ids, key)? {
        if let Some(history) = history.get_mut(&card) {
            history.failed_to_start = Some(failed_to_start);
        }
    }
    // Recovery is sparse: seek actual batches before reading wait/event data,
    // instead of adding correlated work to every card's historical verdict.
    let family = review_family_cte(&placeholders, key);
    let mut recovery = conn.prepare(&format!(
        "{family}
         SELECT o.card,
            COALESCE(batch.quota_parked_reason, (SELECT e.dispatch_wait_reason FROM pr_review_batch_members m
                JOIN work_executions e ON e.id=m.execution_id WHERE m.batch_id=batch.id AND m.status='pending'
                AND e.dispatch_not_before_source IN ('driver_quota','driver_cli_admission') LIMIT 1)),
            (SELECT group_concat(summary, char(10)) FROM (SELECT summary FROM review_driver_events
                WHERE batch_id=batch.id ORDER BY id))
         FROM owners o JOIN pr_review_batches batch ON batch.cycle_root_id=o.id AND batch.phase='pre_merge'
         JOIN tasks root ON root.id=o.id AND batch.target_sha=root.pr_head_sha
         WHERE NOT EXISTS(SELECT 1 FROM pr_review_batches newer
            WHERE newer.cycle_root_id=batch.cycle_root_id AND newer.phase=batch.phase
              AND newer.target_sha=batch.target_sha AND newer.generation > batch.generation)"
    ))?;
    let mut rows = recovery.query(rusqlite::params_from_iter(ids))?;
    // With recovery off, parked reasons hold unsanitized provider text.
    let show_wait = super::review_driver_recovery::enabled(conn)?;
    while let Some(row) = rows.next()? {
        if let Some(history) = history.get_mut(&row.get::<_, String>(0)?) {
            history.driver_wait = if show_wait { row.get(1)? } else { None };
            history.driver_events = row.get(2)?;
        }
    }
    let non_blocking_verdicts: Vec<(String, String, u32)> = history
        .values()
        .filter_map(|h| {
            let verdict_id = h.verdict_id.as_ref()?;
            let head = h.head.as_deref()?;
            let reviewed = h.reviewed_sha.as_deref()?;
            let (outcome, _, count) = h.verdict.as_ref()?;
            if head == reviewed && outcome == REVIEW_GATE_OUTCOME_COMPLETED_CLEAN && *count > 0 {
                Some((verdict_id.clone(), reviewed.to_owned(), u32::try_from(*count).ok()?))
            } else {
                None
            }
        })
        .collect();
    if !non_blocking_verdicts.is_empty() {
        let summaries = crate::review::non_blocking_finding_routing::fetch_routing_summaries_for_verdicts(
            conn,
            &non_blocking_verdicts,
        )?;
        for h in history.values_mut() {
            if let Some(vid) = h.verdict_id.as_deref()
                && let Some(summary) = summaries.get(vid)
            {
                h.non_blocking_routing = Some(summary.clone());
            }
        }
    }
    Ok(history)
}

/// Cards that carry a review badge: any card with a resolved review state.
/// Findings popovers render on Active, InReview, and Done cards that inherit
/// a current-head verdict, so count and severity have to travel with those
/// rows too — not only Review-lane cards.
pub(crate) fn wants_review_badge(row: &Task) -> bool {
    row.ai_review_state.is_some()
}

/// Set `ai_review_badge` on every row from its resolved `ai_review_state`
/// and the history `history_for` supplies for it (none for rows whose owner
/// could not be resolved). Must run after `ai_review_state` is attached.
pub(crate) fn apply_review_badges<'h>(
    tasks: &mut [Task],
    chores: &mut [Task],
    history_for: impl Fn(&Task) -> Option<&'h ReviewBadgeHistory>,
) -> Result<()> {
    for row in tasks.iter_mut().chain(chores.iter_mut()) {
        row.ai_review_badge = None;
        if !wants_review_badge(row) {
            continue;
        }
        let history = history_for(row);
        let state = row.ai_review_state.as_deref().expect("checked by wants_review_badge");
        let mut badge = badge_presentation(state, row.ai_review_stage.as_deref(), history, &row.id);
        if matches!(
            state,
            AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS
                | AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
                | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
        ) && let Some(history) = history
        {
            let details = verdict_badge_details(history, state)?;
            badge.findings_markdown = details.findings_markdown;
            badge.severity_counts = details.severity_counts;
        }
        if state == AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS {
            badge.push_tooltip_line(if row.ai_review_findings_revision_id.is_some() {
                "Click to read the findings in the follow-up revision."
            } else {
                "No separate findings revision is available from this card."
            });
        }
        row.ai_review_badge = Some(Box::new(badge));
    }
    Ok(())
}

/// Cards whose current PR head will not be reviewed without a human because
/// its reviewers never started: the newest pre-merge batch for the owner's
/// root targets the observed head, `failed` without a consolidated verdict,
/// at or past the automatic generation cap, and no member execution of it
/// ever reached `started_at`. Returns each card's generation and last pre-start
/// error. A batch at a superseded head drops out on its own, since the
/// new head gets a fresh generation-1 batch; so does a later explicit batch.
fn failed_to_start_badges(
    conn: &Connection,
    ids: &[String],
    key: ReviewKey,
) -> Result<Vec<(String, FailedReviewStart)>> {
    let placeholders = (1..=ids.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
    let family = review_family_cte(&placeholders, key);
    let sql = format!(
        "{family}
         SELECT o.card, b.generation,
                (SELECT we.last_error FROM pr_review_batch_members m
                 JOIN work_executions we ON we.id = m.execution_id
                 WHERE m.batch_id = b.id AND m.status = 'failed' AND we.last_error IS NOT NULL
                 ORDER BY m.terminal_at DESC, m.attempt DESC, m.id DESC LIMIT 1)
         FROM owners o JOIN tasks root ON root.id = o.id
         JOIN pr_review_batches b ON b.id = (
             SELECT latest.id FROM pr_review_batches latest
             WHERE latest.cycle_root_id = root.id AND latest.phase = 'pre_merge'
             ORDER BY latest.created_at DESC, latest.generation DESC, latest.id DESC LIMIT 1
         )
         WHERE b.status = 'failed'
           AND b.target_sha = NULLIF(root.pr_head_sha, '')
           AND b.generation >= {cap}
           AND NOT EXISTS (SELECT 1 FROM pr_review_verdicts v
                           WHERE v.batch_id = b.id AND v.gate_outcome != '{stale_head}')
           AND {none_started}",
        none_started = crate::review_batches::NO_BATCH_MEMBER_STARTED,
        cap = crate::review_batches::MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS,
        stale_head = crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD,
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids), |row| {
        Ok((
            row.get::<_, String>(0)?,
            FailedReviewStart {
                generation: row.get(1)?,
                last_error: row.get(2)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

struct VerdictBadgeDetails {
    findings_markdown: Option<String>,
    severity_counts: Option<AiReviewSeverityCounts>,
}

fn severity_counts_from_verdict(verdict: &boss_pr_review::SupervisorVerdict) -> Option<AiReviewSeverityCounts> {
    if verdict.findings.is_empty() {
        return None;
    }
    let mut counts = AiReviewSeverityCounts::default();
    for finding in &verdict.findings {
        match finding.severity {
            boss_pr_review::ReviewFindingSeverity::Critical => counts.critical += 1,
            boss_pr_review::ReviewFindingSeverity::High => counts.high += 1,
            boss_pr_review::ReviewFindingSeverity::Medium => counts.medium += 1,
            boss_pr_review::ReviewFindingSeverity::Low => counts.low += 1,
        }
    }
    Some(counts)
}

/// Severity breakdown from the proposal payload, only when it matches the
/// stored (post-filter) `findings_count`. Apply drops suppressed scope
/// findings and holds back standing rejections without rewriting the payload,
/// so an unfiltered tally can disagree with the count on the verdict row.
fn severity_counts_matching_stored(
    verdict: &boss_pr_review::SupervisorVerdict,
    stored_count: Option<i64>,
) -> Option<AiReviewSeverityCounts> {
    let counts = severity_counts_from_verdict(verdict)?;
    let total = counts.critical + counts.high + counts.medium + counts.low;
    (stored_count == Some(total)).then_some(counts)
}

fn verdict_badge_details(history: &ReviewBadgeHistory, state: &str) -> Result<VerdictBadgeDetails> {
    let stored_count = history.verdict.as_ref().map(|v| v.2);
    if let Some(payload) = &history.verdict_payload {
        let payload: boss_protocol::ReviewVerdictProposalPayload = serde_json::from_str(payload)?;
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict)?;
        let severity_counts = severity_counts_matching_stored(&verdict, stored_count);
        let clean = state != AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS && verdict.findings.is_empty();
        if clean && verdict.rejected.is_empty() {
            return Ok(VerdictBadgeDetails {
                findings_markdown: None,
                severity_counts,
            });
        }
        let origin = boss_pr_review::ReviewOrigin {
            pr_number: verdict.pr_url.rsplit('/').next().and_then(|value| value.parse().ok()),
        };
        let mut markdown = if clean {
            verdict.summary.clone()
        } else {
            boss_pr_review::render_revision_instructions(&verdict.to_review_result(), origin)
        };
        let rejected = crate::review_guide_findings::rejected_finding_lines(&verdict);
        if !rejected.is_empty() {
            markdown.push_str("\n\n### Rejected leaf findings\n\n");
            markdown.push_str(&rejected.join("\n"));
        }
        return Ok(VerdictBadgeDetails {
            findings_markdown: Some(markdown),
            severity_counts,
        });
    }
    // Legacy verdicts predate proposals; their existing brief remains readable
    // even on the findings revision itself, where the self-link is suppressed.
    Ok(VerdictBadgeDetails {
        findings_markdown: (state == AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS)
            .then(|| history.revision_description.clone())
            .flatten(),
        severity_counts: None,
    })
}

#[cfg(test)]
fn findings_markdown(history: &ReviewBadgeHistory, state: &str) -> Result<Option<String>> {
    Ok(verdict_badge_details(history, state)?.findings_markdown)
}

/// One owner's badge evidence: the ranked verdict, the head it reviewed, and
/// the findings revision it names. Identical for every card of the family;
/// only the self-link (`findings_revision_id == card`) differs per card.
#[derive(bon::Builder, Clone, Debug)]
#[builder(on(String, into))]
pub struct ReviewBadgeHistory {
    verdict_id: Option<String>,
    current_outcome: Option<String>,
    driver_wait: Option<String>,
    driver_events: Option<String>,
    verdict_payload: Option<String>,
    revision_description: Option<String>,
    /// `tasks.id` of the findings revision the ranked verdict names, when
    /// that row still exists.
    findings_revision_id: Option<String>,
    head: Option<String>,
    reviewed_sha: Option<String>,
    verdict: Option<(String, String, i64)>,
    revision: Option<(String, String, bool)>,
    /// Details when the current head's last
    /// automatic review batch failed because no reviewer ever started; see
    /// [`failed_to_start_badges`].
    failed_to_start: Option<FailedReviewStart>,
    /// Persisted routing summary for completed non-blocking findings on the
    /// current head.
    non_blocking_routing: Option<NonBlockingReviewRoutingSummary>,
}

#[derive(Clone, Debug)]
pub struct FailedReviewStart {
    generation: i64,
    last_error: Option<String>,
}

/// Longest `last_error` excerpt shown in a badge tooltip. Recovery errors
/// name every commit involved and run to many hundreds of characters; the
/// attention item carries them in full.
const FAILED_TO_START_ERROR_CHARS: usize = 240;

fn failed_to_start_explanation(generation: i64, last_error: Option<&str>) -> String {
    let mut text = format!(
        "Automated review of the current PR head failed to start: every reviewer in the last \
         automatic review batch (generation {generation}) failed before a review session began, \
         and the engine will not schedule another review of this head on its own. Fix the \
         dispatch problem, then start a review explicitly or push a new head."
    );
    if let Some(error) = last_error {
        let mut excerpt: String = error.chars().take(FAILED_TO_START_ERROR_CHARS).collect();
        if excerpt.len() < error.len() {
            excerpt.push('…');
        }
        text.push_str(&format!("\nLast error: {excerpt}"));
    }
    text
}

impl ReviewBadgeHistory {
    #[cfg(test)]
    pub(crate) fn non_blocking_routing(&self) -> Option<&NonBlockingReviewRoutingSummary> {
        self.non_blocking_routing.as_ref()
    }

    /// Drop the findings text an owner in `state` will never render, so a
    /// cached entry holds the tooltip evidence and not a verdict payload.
    /// Clean states still keep the payload: a rejection ledger can appear
    /// on an otherwise-clean badge.
    pub(crate) fn trimmed_for(mut self, state: Option<&str>) -> Self {
        if !matches!(
            state,
            Some(
                AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS
                    | AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
                    | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
            )
        ) {
            self.verdict_payload = None;
            self.revision_description = None;
        }
        self
    }
}

fn live_revision_status_label(status: &str) -> &'static str {
    match status {
        "todo" => "queued",
        "active" => "running",
        "in_review" => "in review",
        "done" => "done",
        "blocked" => "blocked",
        _ => "pending",
    }
}

fn badge_presentation(
    state: &str,
    stage: Option<&str>,
    history: Option<&ReviewBadgeHistory>,
    card_id: &str,
) -> AiReviewBadge {
    let findings = history.and_then(|h| h.verdict.as_ref()).map(|v| v.2);
    let consolidating = stage.and_then(|stage| stage.parse().ok()) == Some(ReviewStage::Consolidation);
    let failed_to_start = history.and_then(|h| h.failed_to_start.as_ref());
    let skip = history.and_then(|h| h.current_outcome.as_deref());
    let (label, icon, explanation): (String, &str, String) = match state {
        AI_REVIEW_STATE_REVIEWING if consolidating => (
            "Consolidating review findings".into(),
            "arrow.triangle.merge",
            "The reviewers have finished on this head; one agent is consolidating their findings into a single review."
                .into(),
        ),
        AI_REVIEW_STATE_REVIEWING => ("AI reviewing…".into(), "brain", "An AI review pass is running.".into()),
        AI_REVIEW_STATE_REVIEW_QUEUED => (
            "AI review queued".into(),
            "clock",
            history.and_then(|h| h.driver_wait.clone()).unwrap_or_else(|| "Waiting for a review-pool slot.".into()),
        ),
        AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS => (
            findings.map_or_else(|| "AI review: findings".into(), |n| format!("AI review: {n} findings")),
            "exclamationmark.circle.fill",
            "AI review found issues on the current PR head.".into(),
        ),
        AI_REVIEW_STATE_REVIEWED_ALL_CLEAR | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
            if findings.is_some_and(|count| count > 0) =>
        {
            let count = findings.expect("positive count");
            let routing = history.and_then(|h| h.non_blocking_routing.as_ref());
            if let Some(routing) = routing.filter(|r| r.routed_count > 0) {
                let has_fix = routing
                    .destinations
                    .iter()
                    .any(|d| d.action == NonBlockingFindingRouteAction::FixInPr);
                let has_followup = routing
                    .destinations
                    .iter()
                    .any(|d| d.action == NonBlockingFindingRouteAction::FollowUpAfterMerge);
                if routing.remaining_count == 0 {
                    let plural = if routing.total_count == 1 { "" } else { "s" };
                    match (has_fix, has_followup) {
                        (true, false) => (
                            format!("AI review: {} finding{plural} sent to revision", routing.total_count),
                            "checkmark.circle",
                            format!(
                                "All {} non-blocking finding{plural} were sent to a revision on this PR.",
                                routing.total_count
                            ),
                        ),
                        (false, true) => (
                            format!("AI review: {} finding{plural} queued as follow-up", routing.total_count),
                            "checkmark.circle",
                            format!(
                                "All {} non-blocking finding{plural} were queued as follow-up work after merge.",
                                routing.total_count
                            ),
                        ),
                        _ => (
                            format!("AI review: {} finding{plural} routed", routing.total_count),
                            "checkmark.circle",
                            format!(
                                "All {} non-blocking finding{plural} were routed to a revision and queued follow-up work.",
                                routing.total_count
                            ),
                        ),
                    }
                } else {
                    (
                        format!(
                            "AI review: {} remaining ({} routed)",
                            routing.remaining_count, routing.routed_count
                        ),
                        "text.bubble",
                        format!(
                            "{} of {} non-blocking findings routed; {} remaining.",
                            routing.routed_count, routing.total_count, routing.remaining_count
                        ),
                    )
                }
            } else {
                (
                    format!(
                        "AI review: {} non-blocking finding{}",
                        count,
                        if count == 1 { "" } else { "s" }
                    ),
                    "text.bubble",
                    "AI review reported findings but did not require a revision. Read the findings before merging."
                        .into(),
                )
            }
        }
        AI_REVIEW_STATE_REVIEWED_ALL_CLEAR | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
            if skip == Some(REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN) => (
            "AI review: clean (unchanged)".into(),
            "checkmark.seal.fill",
            "No authored change from a clean-reviewed head. Clean clearance carries forward for merge purposes; no additional review was run.".into(),
        ),
        AI_REVIEW_STATE_REVIEWED_ALL_CLEAR => (
            "AI review: clean".into(),
            "checkmark.seal.fill",
            "AI review passed for the current PR head. Required CI checks passed and no revisions are pending.".into(),
        ),
        AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING => (
            "AI review: clean".into(),
            "checkmark.seal.fill",
            "AI review passed for the current PR head. CI, mergeability, or work in progress still prevent readiness."
                .into(),
        ),
        // The head is unreviewed and will stay so: the reviewers could not
        // start and the automatic generations are spent. Distinct from both
        // "No AI review scheduled" and the ordinary "not yet" so the card does
        // not read as merely unscheduled or waiting.
        _ if failed_to_start.is_some() => {
            let FailedReviewStart { generation, last_error } = failed_to_start.expect("checked");
            (
                "AI review failed to start".into(),
                "exclamationmark.triangle",
                failed_to_start_explanation(*generation, last_error.as_deref()),
            )
        }
        AI_REVIEW_STATE_NOT_REVIEWED | AI_REVIEW_STATE_REVIEW_NOT_REQUIRED
            if skip == Some(REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP) => (
            "AI review: cycle limit reached".into(),
            "exclamationmark.circle",
            "Automatic review stopped at the cycle limit. This head is not cleared by AI review. Start a review explicitly to review this head; no automatic review is queued.".into(),
        ),
        AI_REVIEW_STATE_NOT_REVIEWED | AI_REVIEW_STATE_REVIEW_NOT_REQUIRED
            if skip == Some(REVIEW_GATE_OUTCOME_SKIPPED_NOOP) => (
            "AI review: not verified clean".into(),
            "minus.circle",
            "Review was skipped as a no-op or small change, but clean equivalence was not established. This is not an AI-reviewed-clean verdict. Start a review explicitly for an AI verdict; no automatic review is queued. Merge intent may still treat a chain of no-op skips from the approved head as nothing to review.".into(),
        ),
        // A card with a PR is never "not required" by kind (that is decided
        // before any history exists), so for it this means the engine has
        // nothing running or scheduled for the head — the head may be
        // unreviewed. Say that rather than claim review was unnecessary.
        AI_REVIEW_STATE_REVIEW_NOT_REQUIRED if history.is_some() => (
            "No AI review scheduled".into(),
            "minus.circle",
            "No AI review of the current PR head is running or scheduled: it was skipped as unchanged or capped, \
             its automatic review attempts are spent or failed, or a push made one unnecessary. \
             This does not mean the head was reviewed."
                .into(),
        ),
        AI_REVIEW_STATE_REVIEW_NOT_REQUIRED => (
            "AI review not required".into(),
            "minus.circle",
            "This kind of work item does not require AI review.".into(),
        ),
        _ => (
            "Not reviewed: latest commit".into(),
            "questionmark.circle",
            "The current PR head has no completed AI review, or its head is not yet known.".into(),
        ),
    };
    let finding_count = if matches!(
        state,
        AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS
            | AI_REVIEW_STATE_REVIEWED_ALL_CLEAR
            | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
    ) {
        findings.and_then(|n| u32::try_from(n).ok())
    } else {
        None
    };
    let (findings_revision_title, findings_revision_status) = history
        .and_then(|h| h.revision.as_ref())
        .map(|(name, status, _)| (Some(name.clone()), Some(live_revision_status_label(status).to_owned())))
        .unwrap_or((None, None));
    let non_blocking_routing = if matches!(
        state,
        AI_REVIEW_STATE_REVIEWED_ALL_CLEAR | AI_REVIEW_STATE_REVIEWED_CLEAN_PENDING
    ) {
        history.and_then(|h| h.non_blocking_routing.clone())
    } else {
        None
    };
    let mut badge = AiReviewBadge {
        label,
        system_image: icon.into(),
        tooltip: explanation.clone(),
        last_review: None,
        tooltip_after_review: None,
        findings_markdown: None,
        finding_count,
        findings_revision_title,
        findings_revision_status,
        severity_counts: None,
        skip_gate_outcome: skip
            .filter(|outcome| crate::review_verdicts::SKIPPED_GATE_OUTCOMES.contains(outcome))
            .map(str::to_owned),
        non_blocking_routing,
    };
    let Some(history) = history else { return badge };
    if let Some(events) = &history.driver_events {
        badge.tooltip.push_str(&format!("\n{events}"));
    }
    let short = |sha: &str| sha.chars().take(7).collect::<String>();
    if let Some(sha) = &history.reviewed_sha {
        let verdict = history.verdict.as_ref();
        badge.last_review = Some(AiReviewLastReview {
            reviewed_sha: sha.clone(),
            reviewed_at: verdict.and_then(|(_, date, _)| date.parse().ok()),
            finding_count: verdict.map(|(_, _, count)| *count),
            completed_clean: verdict.is_some_and(|(outcome, ..)| outcome == REVIEW_GATE_OUTCOME_COMPLETED_CLEAN),
        });
        match &history.head {
            Some(head) if head != sha => badge.push_tooltip_line(&format!(
                "Current head {} differs from the reviewed commit.",
                short(head)
            )),
            None => badge.push_tooltip_line("Current PR head is not yet known."),
            _ => {}
        }
    } else {
        badge.push_tooltip_line("No reviewed commit is recorded.");
    }
    if let Some((name, status, delivered)) = &history.revision {
        let status_label = match status.as_str() {
            "todo" => "Backlog",
            "active" => "Doing",
            "in_review" => "Review",
            "done" => "Done",
            "blocked" => "Blocked",
            _ => status,
        };
        if history.findings_revision_id.as_deref() == Some(card_id) {
            badge.push_tooltip_line(&format!("This revision addresses the findings ({status_label})."));
        } else {
            badge.push_tooltip_line(&format!("Findings revision: {name} ({status_label})."));
        }
        if *delivered
            && failed_to_start.is_none()
            && matches!(
                state,
                AI_REVIEW_STATE_NOT_REVIEWED | AI_REVIEW_STATE_REVIEW_NOT_REQUIRED
            )
        {
            badge
                .tooltip_tail_mut()
                .push_str(" Findings addressed; the fix has not been AI-reviewed.");
            if history.head.is_some() && history.head == history.reviewed_sha {
                let replacement = if state == AI_REVIEW_STATE_REVIEW_NOT_REQUIRED {
                    "The findings revision delivered without a new commit. No subsequent AI review is recorded or scheduled."
                } else {
                    "The findings revision delivered without a new commit. No subsequent AI review is recorded."
                };
                badge.tooltip = badge.tooltip.replacen(explanation.as_str(), replacement, 1);
                badge.label = "Findings addressed".into();
                badge.system_image = "checkmark.circle".into();
            }
        }
    }
    if let Some(routing) = badge
        .non_blocking_routing
        .as_ref()
        .filter(|r| !r.destinations.is_empty())
    {
        for dest in &routing.destinations {
            let kind_label = match dest.action {
                NonBlockingFindingRouteAction::FixInPr => "Revision",
                NonBlockingFindingRouteAction::FollowUpAfterMerge => "Queued follow-up",
            };
            let status_label = live_revision_status_label(dest.status.as_str());
            let n = dest.finding_ids.len();
            let plural = if n == 1 { "" } else { "s" };
            badge.tooltip.push_str(&format!(
                "\n{kind_label}: {} ({status_label}) — {n} finding{plural}.",
                dest.title
            ));
        }
    }
    badge
}

/// The `family(root, id, depth)` CTE shared by the review projection and
/// the board-review cache key read, expanded to a literal so both can be
/// built with `concat!`. It seeds from an `owners(card, id)` CTE and walks
/// revision children through the covering `idx_tasks_parent_kind_id`; the
/// key read must see exactly the rows the projection reads, so there is one
/// definition of the walk (kind filter, depth bound, seeding).
macro_rules! family_recursive_sql {
    () => {
        "family(root, id, depth) AS (
            SELECT DISTINCT id, id, 0 FROM owners
            UNION ALL
            SELECT f.root, t.id, f.depth + 1 FROM family f
            JOIN tasks t INDEXED BY idx_tasks_parent_kind_id ON t.parent_task_id = f.id
            WHERE t.kind = 'revision' AND f.depth < 64
         )"
    };
}
pub(crate) use family_recursive_sql;

fn informative_gate_outcomes_sql() -> String {
    crate::review_verdicts::INFORMATIVE_GATE_OUTCOMES
        .iter()
        .map(|outcome| format!("'{outcome}'"))
        .collect::<Vec<_>>()
        .join(",")
}

fn current_head_gate_outcomes_sql() -> String {
    crate::review_verdicts::INFORMATIVE_GATE_OUTCOMES
        .iter()
        .chain(crate::review_verdicts::SKIPPED_GATE_OUTCOMES.iter())
        .map(|outcome| format!("'{outcome}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// SQL boolean over `root` (a PR owner's `tasks` row) and the `family` CTE:
/// the current head still has a review coming — or one the engine will
/// recover — so "not reviewed" is a wait, not a final answer. The recovery
/// terms are built from the same fragments the recovery sweep queries with
/// (`dead_pr_review_attempt_sql`, `latest_pr_review_attempt_sql`,
/// `dead_review_recovery_eligible_sql`, `pre_merge_batch_owns_review_recovery_sql`),
/// so the projection and the scheduler cannot drift apart.
fn review_due_sql() -> String {
    let dispatch_failed = crate::review_recovery_eligibility::dispatch_failed_review_due_sql("root.id");
    let needs_readmission = crate::review_batches::pre_merge_review_needs_readmission_sql("root.id");
    let batch_owns = crate::review_batches::pre_merge_batch_owns_review_recovery_sql("root.id");
    let root_upkeep = crate::parking::upkeep_eligible_task_sql("root");
    let marked_upkeep = crate::parking::upkeep_eligible_task_sql("marked");
    let dead_we = crate::review_verdicts::dead_pr_review_attempt_sql("we");
    let dead_we3 = crate::review_verdicts::dead_pr_review_attempt_sql("we3");
    let latest_we = crate::review_verdicts::latest_pr_review_attempt_sql("we", "we2");
    let candidate_where = crate::review_verdicts::dead_pr_review_candidate_where_sql("cand", "we", "we2");
    let churn_cutoff = boss_engine_utils::epoch_time::now_epoch_secs() - ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS;
    let churn_threshold = ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD;
    // Family probes start from the CTE and seek each member's executions /
    // attention by work_item_id. A JOIN that starts from those tables walks
    // every historical row on the 15s unexplained-wait timer.
    let live_pr_review = "EXISTS(SELECT 1 FROM family f
                CROSS JOIN work_executions we INDEXED BY work_executions_item_kind_status_finished_idx
                  ON we.work_item_id = f.id AND we.kind = 'pr_review'
                WHERE f.root = root.id
                  AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned'))";
    let deferred_admission = format!(
        "({root_upkeep}
          AND EXISTS(SELECT 1 FROM family f
                     CROSS JOIN tasks marked ON marked.id = f.id
                     CROSS JOIN work_attention_items ai INDEXED BY work_attention_items_work_item_idx
                       ON ai.work_item_id = f.id
                     WHERE f.root = root.id
                       AND {marked_upkeep}
                       AND ai.kind = 'pr_review_admission_deferred'
                       AND ai.status = 'open'))"
    );
    let latest_dead_pr_review = format!(
        "EXISTS(SELECT 1 FROM family f
                CROSS JOIN work_executions we INDEXED BY work_executions_item_kind_status_finished_idx
                  ON we.work_item_id = f.id AND we.kind = 'pr_review'
                WHERE f.root = root.id
                  AND {dead_we} AND {latest_we})"
    );
    let recoverable_dead_pr_review = format!(
        "(NOT {batch_owns}
          AND EXISTS(SELECT 1 FROM family f
                     CROSS JOIN tasks cand INDEXED BY sqlite_autoindex_tasks_1 ON cand.id = f.id
                     CROSS JOIN work_executions we INDEXED BY work_executions_item_kind_status_finished_idx
                       ON we.work_item_id = cand.id
                     WHERE f.root = root.id
                       AND {candidate_where}
                       AND NOT EXISTS(SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = we.id)
                       AND (SELECT COUNT(*) FROM work_executions we3 INDEXED BY work_executions_item_kind_status_finished_idx
                            WHERE we3.work_item_id = cand.id
                              AND we3.kind = 'pr_review'
                              AND CAST(we3.created_at AS INTEGER) >= {churn_cutoff}
                              AND {dead_we3}) < {churn_threshold}))"
    );
    format!(
        "(NULLIF(root.pr_head_sha, '') IS NULL AND NOT {latest_dead_pr_review})
         OR (root.status = 'active' AND {root_upkeep} AND root.deleted_at IS NULL)
         OR {live_pr_review}
         OR EXISTS(SELECT 1 FROM pr_review_batches b
                   WHERE b.cycle_root_id = root.id AND b.phase = 'pre_merge'
                     AND b.status NOT IN ('completed', 'failed'))
         OR {deferred_admission}
         OR ({root_upkeep} AND {needs_readmission})
         OR {dispatch_failed}
         OR {recoverable_dead_pr_review}"
    )
}

/// Production SQL for [`fetch_review_due`]. Exposed so the query-plan test
/// can `EXPLAIN` the same statement the wait classifier and board run.
pub(crate) fn review_due_heads_sql(placeholders: &str, key: ReviewKey) -> String {
    let family = review_family_cte(placeholders, key);
    let due = review_due_sql();
    format!(
        "{family}
         SELECT o.card FROM owners o JOIN tasks root ON root.id = o.id
         WHERE NULLIF(root.pr_url, '') IS NOT NULL AND ({due})"
    )
}

/// Production SQL for [`fetch_verdict_heads`]. Exposed so the query-plan test
/// can `EXPLAIN` the same statement the board runs. Every input is covered by
/// the board review cache epoch; volatile readiness is [`review_due_sql`].
pub(crate) fn current_heads_sql(placeholders: &str, key: ReviewKey) -> String {
    let verdict = current_head_verdict_id_sql();
    let family = review_family_cte(placeholders, key);
    format!(
        "{family}
         SELECT o.card, v.gate_outcome, v.revision_task_id,
                root.ci_required_state, root.pr_mergeable_state,
                root.status = 'active' OR EXISTS(SELECT 1 FROM family f
                       CROSS JOIN tasks t INDEXED BY sqlite_autoindex_tasks_1 ON t.id = f.id
                       WHERE f.root = root.id AND t.kind = 'revision'
                         AND t.deleted_at IS NULL AND t.status IN ('todo', 'active', 'blocked')),
                EXISTS(SELECT 1 FROM tasks r
                       WHERE r.id = v.revision_task_id AND r.kind = 'revision'
                         AND r.deleted_at IS NULL AND r.status IN ('in_review', 'done')
                         AND EXISTS(SELECT 1 FROM work_executions we
                                    WHERE we.id = (SELECT e.id FROM work_executions e
                                                   WHERE e.work_item_id = r.id AND e.status = 'completed'
                                                     AND e.kind = 'revision_implementation'
                                                   ORDER BY e.finished_at DESC, e.id DESC LIMIT 1)
                                      AND (we.pr_head_after IS NULL OR we.pr_head_after = v.head_sha))),
                v.findings_count, v.batch_id, v.revision_warranted,
                CASE WHEN v.gate_outcome = '{completed_with_findings}' AND v.revision_task_id IS NULL THEN
                    (SELECT COUNT(*) FROM pr_review_scope_decisions d
                     JOIN tasks chore ON chore.id = d.decision_task_id AND chore.deleted_at IS NULL
                     JOIN operator_questions oq ON oq.work_item_id = chore.id AND oq.status = 'open'
                     WHERE d.answer = 'unanswered' AND d.work_item_id = root.id)
                ELSE 0 END
         FROM owners o JOIN tasks root ON root.id = o.id
         LEFT JOIN pr_review_verdicts v ON v.id = {verdict}
         WHERE NULLIF(root.pr_url, '') IS NOT NULL",
        completed_with_findings = REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    )
}

/// SQL scalar over `root` (a PR owner's `tasks` row) and the `family` CTE:
/// the id of the verdict that settles the owner's observed PR head. The
/// newest informative verdict for that exact head wins; failing one, the
/// newest skip. The one definition of "the verdict at the current head",
/// shared by the card projection and [`current_head_gate_outcome`].
pub(crate) fn current_head_verdict_id_sql() -> String {
    verdict_id_at_head_sql("NULLIF(root.pr_head_sha, '')")
}

/// [`current_head_verdict_id_sql`] for the head named by the SQL expression
/// `head`: the verdict that settles the owner at that head.
fn verdict_id_at_head_sql(head: &str) -> String {
    let informative_outcomes = informative_gate_outcomes_sql();
    let all_outcomes = current_head_gate_outcomes_sql();
    format!(
        "(
             SELECT rv.id FROM pr_review_verdicts rv
             JOIN family f ON f.id = rv.work_item_id AND f.root = root.id
             WHERE rv.head_sha = {head}
               AND rv.gate_outcome IN ({all_outcomes})
             ORDER BY (rv.gate_outcome IN ({informative_outcomes})) DESC, rv.created_at DESC, rv.id DESC LIMIT 1
         )"
    )
}

/// The gate outcome of the verdict that settles `owner_id`'s observed PR
/// head, or `None` when the owner has no bound PR, no observed head, or no
/// verdict for that head. Unlike the card's `ai_review_state`, this keeps a
/// no-op skip apart from a skip at the review-cycle cap.
pub(crate) fn current_head_gate_outcome(conn: &Connection, owner_id: &str) -> Result<Option<String>> {
    let family = review_family_cte("?1", ReviewKey::Owner);
    let verdict = current_head_verdict_id_sql();
    let sql = format!(
        "{family}
         SELECT v.gate_outcome
         FROM owners o JOIN tasks root ON root.id = o.id
         JOIN pr_review_verdicts v ON v.id = {verdict}
         WHERE NULLIF(root.pr_url, '') IS NOT NULL"
    );
    Ok(conn.query_row(&sql, [owner_id], |row| row.get(0)).optional()?)
}

/// Legacy owners with no observed head can recover their newest revision;
/// observed heads can recover only the findings revision of their current verdict.
pub(crate) fn current_head_has_findings_revision(conn: &Connection, owner: &str, revision: &str) -> Result<bool> {
    let family = review_family_cte("?1", ReviewKey::Owner);
    let verdict = current_head_verdict_id_sql();
    Ok(conn.query_row(
        &format!(
            "{family}
        SELECT NULLIF(root.pr_head_sha, '') IS NULL OR EXISTS(
            SELECT 1 FROM pr_review_verdicts v WHERE v.id = {verdict}
              AND v.revision_task_id = ?2)
        FROM tasks root WHERE root.id = ?1"
        ),
        params![owner, revision],
        |r| r.get(0),
    )?)
}

/// The gate outcome of the verdict that settles `owner_id` at `head_sha`,
/// the same way [`current_head_gate_outcome`] settles the observed head.
pub(crate) fn gate_outcome_at_head(conn: &Connection, owner_id: &str, head_sha: &str) -> Result<Option<String>> {
    let family = review_family_cte("?1", ReviewKey::Owner);
    let verdict = verdict_id_at_head_sql("?2");
    let sql = format!(
        "{family}
         SELECT v.gate_outcome
         FROM owners o JOIN tasks root ON root.id = o.id
         JOIN pr_review_verdicts v ON v.id = {verdict}
         WHERE NULLIF(root.pr_url, '') IS NOT NULL"
    );
    Ok(conn
        .query_row(&sql, params![owner_id, head_sha], |row| row.get(0))
        .optional()?)
}

/// Production SQL for [`fetch_badge_histories`]. Exposed so the query-plan test
/// can `EXPLAIN` the same statement the board runs.
pub(crate) fn badge_histories_sql(placeholders: &str, key: ReviewKey) -> String {
    let outcomes = informative_gate_outcomes_sql();
    let current_verdict = current_head_verdict_id_sql();
    let family = review_family_cte(placeholders, key);
    format!(
        "{family}, ranked AS (
            SELECT o.card, v.*, ROW_NUMBER() OVER (
                PARTITION BY o.card ORDER BY
                    COALESCE(v.head_sha = NULLIF(root.pr_head_sha, ''), 0) DESC,
                    v.created_at DESC, v.id DESC) AS rank
            FROM owners o JOIN tasks root ON root.id = o.id
            JOIN family f ON f.root = root.id
            JOIN pr_review_verdicts v ON v.work_item_id = f.id
            WHERE v.gate_outcome IN ({outcomes}) AND NULLIF(v.head_sha, '') IS NOT NULL
         )
         SELECT o.card, NULLIF(root.pr_head_sha, ''),
                COALESCE(v.head_sha, NULLIF(root.last_reviewed_sha, '')),
                v.created_at, v.gate_outcome, v.findings_count, r.name, r.status,
                r.status IN ('in_review', 'done') AND r.deleted_at IS NULL AND EXISTS(
                    SELECT 1 FROM work_executions e WHERE e.work_item_id = r.id
                    AND e.kind = 'revision_implementation' AND e.status = 'completed'),
                r.id, p.payload_json, r.description,
                (SELECT current.gate_outcome FROM pr_review_verdicts current WHERE current.id = {current_verdict}),
                v.id
         FROM owners o JOIN tasks root ON root.id = o.id
         LEFT JOIN ranked v ON v.card = o.card AND v.rank = 1
         LEFT JOIN tasks r ON r.id = v.revision_task_id
         LEFT JOIN worker_proposals p ON p.id = v.proposal_id
             AND p.kind = 'review_verdict' AND p.state = 'applied'"
    )
}

/// The `owners(card, id)` and `family(root, id, depth)` CTEs both review
/// queries select from. `Card` resolves each id's owner by walking up its
/// revision chain; `Owner` takes the ids as the owners themselves.
pub(crate) fn review_family_cte(placeholders: &str, key: ReviewKey) -> String {
    let owners = match key {
        ReviewKey::Card => format!(
            "ancestors(card, id, depth) AS (
            SELECT id, id, 0 FROM tasks WHERE id IN ({placeholders})
            UNION ALL
            SELECT a.card, t.parent_task_id, a.depth + 1
            FROM ancestors a JOIN tasks t ON t.id = a.id
            WHERE t.kind = 'revision' AND t.parent_task_id IS NOT NULL AND a.depth < 64
         ), owners AS (
            SELECT a.card, t.id FROM ancestors a JOIN tasks t ON t.id = a.id
            WHERE t.kind != 'revision'
         )"
        ),
        ReviewKey::Owner => format!(
            "owners(card, id) AS (
            SELECT id, id FROM tasks WHERE id IN ({placeholders}) AND kind != 'revision'
         )"
        ),
    };
    format!("WITH RECURSIVE {owners}, {}", family_recursive_sql!())
}

#[cfg(test)]
#[path = "review_badge_tests.rs"]
mod tests;
