//! The decision raised for the repo owner when a revision worker rejects too
//! many review findings, or a severe one.
//!
//! Every scope disposition needs the owner's approval before the finding is
//! resolved. Rejections need approval when they cross the severity or majority
//! threshold. Both use the same durable question and answer path.
//!
//! A rejection is recorded without asking (see [`super::finding_dispositions`]).
//! Two things make it need the owner: more than half of the revision's findings
//! are rejected, or any critical or high finding is. Either marks the work
//! item's rejections `triggered_confirmation`. The owner is asked for the
//! uncovered rejections together; a later rejection after a Confirm or Overturn
//! raises a fresh decision covering only the new uncovered rows.
//!
//! The question is an ordinary multiple-choice operator question, so it shows
//! on the board's decision surface and parks and resumes the item like any
//! other. It is raised by the worker's own `blocked` declaration, or by the
//! engine when that worker ends without declaring (crash, reap, nudge breaker).
//! The engine refuses the worker's `delivered` / `no-changes-needed`
//! declaration while a decision is owed ([`refuse_unconfirmed_finish`]) and
//! spells out the exact command, so the decision cannot be skipped. The answer
//! is written back onto the rejections ([`record_answer`]), where
//! `boss report findings` reads it.

use super::*;
use boss_pr_review::{ReviewFindingSeverity, parse_revision_findings};
use boss_protocol::{
    ExecutionKind, FindingDisposition, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, RunDoneOutcome,
};

pub(crate) const MIGRATION_ID: &str = "20261130_1900_finding_disposition_confirmation_question";

/// The rejection choices, in the order the card shows them. Running revisions
/// resume with the recorded answer; confirming a recovered delivered revision
/// restores it to review.
pub const CONFIRM_REJECTIONS: &str = "Confirm: the rejections stand";
pub const OVERTURN_REJECTIONS: &str = "Overturn: fix the rejected findings";
const CONFIRM_SCOPE: &str = "Confirm: accept the scope disposition";
const REJECT_SCOPE: &str = "Reject: fix the finding in this PR";
const CONFIRM_MIXED: &str = "Confirm: accept the scope dispositions and rejections";
const REJECT_MIXED: &str = "Reject: fix the scoped and rejected findings";
pub(crate) const RECOVERED_REVIEW_PROPOSAL: &str = "engine:finding_confirmation:in_review";

/// What the owner's answer is stored as on the rejections.
pub const ANSWER_CONFIRMED: &str = "confirmed";
pub const ANSWER_OVERTURNED: &str = "overturned";

/// Add the link from a rejection to the decision that covers it.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !super::schema_init::table_has_column(conn, "pr_review_finding_dispositions", "confirmation_question_id")? {
        conn.execute_batch("ALTER TABLE pr_review_finding_dispositions ADD COLUMN confirmation_question_id TEXT;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS pr_review_finding_dispositions_question_idx
             ON pr_review_finding_dispositions(confirmation_question_id);",
    )?;
    Ok(())
}

/// Whether a disposition on a finding of this severity is, by itself, enough
/// to need the owner.
fn is_high_severity(severity: &ReviewFindingSeverity) -> bool {
    matches!(severity, ReviewFindingSeverity::Critical | ReviewFindingSeverity::High)
}

/// Whether `rejected` of `total` findings is more than half.
pub(crate) fn is_majority(rejected: usize, total: usize) -> bool {
    total > 0 && rejected * 2 > total
}

/// After a rejection of a finding of `severity` is stored: mark uncovered
/// rejections as needing the owner when this rejection crosses the threshold
/// (high/critical severity, or non-overturned rejections exceed half of the
/// revision's findings) or when an unraised decision is already owed.
///
/// Rejections already linked to a pending or answered decision are untouched,
/// so a later rejection after a prior Confirm or Overturn raises a fresh
/// decision covering only the new uncovered rejections.
pub(crate) fn evaluate_trigger(
    tx: &Connection,
    work_item_id: &str,
    findings_total: usize,
    severity: &ReviewFindingSeverity,
) -> Result<()> {
    let rejected: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT finding_id) FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND (owner_answer IS NULL OR owner_answer != ?2)
           AND disposition != ?3",
        params![
            work_item_id,
            ANSWER_OVERTURNED,
            FindingDisposition::ScopeDisposition.as_str()
        ],
        |row| row.get(0),
    )?;
    let has_owed: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pr_review_finding_dispositions WHERE work_item_id = ?1 AND {OWED} AND disposition != 'scope_disposition')"),
        [work_item_id],
        |row| row.get(0),
    )?;
    let crossed = is_high_severity(severity) || is_majority(usize::try_from(rejected)?, findings_total);
    if crossed || has_owed {
        tx.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1, updated_at = ?2
             WHERE work_item_id = ?1
               AND triggered_confirmation = 0
               AND confirmation_question_id IS NULL
               AND owner_answer IS NULL
               AND disposition != ?3",
            params![
                work_item_id,
                now_string(),
                FindingDisposition::ScopeDisposition.as_str()
            ],
        )?;
    }
    Ok(())
}

/// The finding ids the owner overturned a rejection of, for `work_item_id`.
pub(crate) fn overturned_finding_ids(conn: &Connection, work_item_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT finding_id FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND owner_answer = ?2",
    )?;
    let ids = stmt.query_map(params![work_item_id, ANSWER_OVERTURNED], |row| row.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

const OWED: &str = "triggered_confirmation = 1 AND owner_answer IS NULL";

/// Wording for the decision card and the refusal template: does not presume
/// Confirm, and is correct for every rejection disposition.
const DECISION_RECOMMENDATION: &str =
    "I recommend checking each rejection's evidence below: Confirm if it holds, Overturn otherwise.";

/// A rejection the owner still has to rule on. Title is looked up from the
/// revision description at format time so this stays a five-field row.
#[derive(Clone)]
struct OwedRejection {
    finding_id: String,
    severity: String,
    disposition: String,
    evidence: String,
    review_round: i64,
}

fn owed_rejections(
    conn: &Connection,
    work_item_id: &str,
) -> Result<(
    Vec<OwedRejection>,
    HashMap<String, boss_pr_review::ParsedRevisionFinding>,
)> {
    let mut stmt = conn.prepare(&format!(
        "SELECT finding_id, severity, disposition, evidence, review_round
         FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND {OWED} ORDER BY created_at, id"
    ))?;
    let rows: Vec<OwedRejection> = stmt
        .query_map([work_item_id], |row| {
            Ok(OwedRejection {
                finding_id: row.get(0)?,
                severity: row.get(1)?,
                disposition: row.get(2)?,
                evidence: row.get(3)?,
                review_round: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let titles = query_task(conn, work_item_id)?
        .map(|task| {
            parse_revision_findings(&task.description)
                .into_iter()
                .map(|finding| (finding.id.clone(), finding))
                .collect()
        })
        .unwrap_or_default();
    Ok((rows, titles))
}

/// Whether `question` is the recognised confirm/overturn multiple-choice
/// decision whose answers [`record_answer`] can map back onto rejections.
pub(crate) fn is_confirmation_decision(question: &OperatorQuestion) -> bool {
    [
        (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS),
        (CONFIRM_SCOPE, REJECT_SCOPE),
        (CONFIRM_MIXED, REJECT_MIXED),
    ]
    .into_iter()
    .any(|pair| matches_choices(question, pair))
}

fn matches_choices(question: &OperatorQuestion, pair: (&str, &str)) -> bool {
    let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type else {
        return false;
    };
    choices.len() == 2 && choices.iter().any(|c| c == pair.0) && choices.iter().any(|c| c == pair.1)
}

fn decision_choices(owed: &[OwedRejection]) -> (&'static str, &'static str) {
    let scopes = owed
        .iter()
        .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
        .count();
    if scopes == 0 {
        (CONFIRM_REJECTIONS, OVERTURN_REJECTIONS)
    } else if scopes == owed.len() {
        (CONFIRM_SCOPE, REJECT_SCOPE)
    } else {
        (CONFIRM_MIXED, REJECT_MIXED)
    }
}

fn format_owed_list(owed: &[OwedRejection], titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>) -> String {
    owed.iter()
        .map(|r| {
            let finding = titles.get(&r.finding_id);
            let title = finding.map_or("", |f| f.title.as_str());
            let detail = finding.map_or("", |f| f.detail.as_str());
            format!(
                "- {} [{}] {title} ({}, round {})\n  Finding: {detail}\n  Evidence: {}",
                r.finding_id,
                r.severity,
                r.disposition,
                r.review_round,
                r.evidence.trim().replace('\n', " ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn decision_explanation(
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
) -> String {
    let list = format_owed_list(owed, titles);
    let (confirm, reject) = decision_choices(owed);
    if confirm == CONFIRM_MIXED {
        let scopes: Vec<_> = owed
            .iter()
            .filter(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
            .cloned()
            .collect();
        let rejections: Vec<_> = owed
            .iter()
            .filter(|r| r.disposition != boss_protocol::SCOPE_DISPOSITION)
            .cloned()
            .collect();
        return format!(
            "Context:\nThe revision proposes leaving some findings out of this PR and rejects other findings as wrongly raised.\n{confirm}: accept both the scope dispositions and the rejections.\n{reject}: resume the revision to fix both sets of findings.\nRecommendation:\nConfirm only if the evidence supports both sets; otherwise reject.\nDetails:\nScope dispositions:\n{}\nRejected findings:\n{}",
            format_owed_list(&scopes, titles),
            format_owed_list(&rejections, titles)
        );
    }
    if confirm == CONFIRM_SCOPE {
        return format!(
            "Context:\nThe revision proposes leaving review findings out of this PR. Check the finding and evidence before deciding.\n\
             {CONFIRM_SCOPE}: accept the recorded dispositions and allow the PR to proceed.\n\
             {REJECT_SCOPE}: resume the revision to fix these findings in this PR.\n\
             Recommendation:\nConfirm if the evidence justifies the scope; reject if the finding must be fixed here.\n\
             Details:\n{list}"
        );
    }
    format!(
        "Context:\nThis revision rejected review findings as wrong, with evidence, and the repo owner \
         has to confirm that. The rejections are listed under Details.\n\
         {CONFIRM_REJECTIONS}: the rejections stand and the revision is finished without changing code for them.\n\
         {OVERTURN_REJECTIONS}: the revision is restarted and fixes those findings.\n\
         Recommendation:\n{DECISION_RECOMMENDATION}\n\
         Details:\n{list}"
    )
}

/// Build the engine-owned confirm/overturn decision covering `owed`.
fn build_decision_question(
    owed: &[OwedRejection],
    titles: &HashMap<String, boss_pr_review::ParsedRevisionFinding>,
) -> OperatorQuestion {
    let (confirm, reject) = decision_choices(owed);
    let text = if confirm == CONFIRM_MIXED {
        "Accept the scope dispositions and confirm the other findings were wrongly raised?".into()
    } else if confirm == CONFIRM_SCOPE {
        let first = owed
            .iter()
            .find(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION)
            .unwrap_or(&owed[0]);
        let rest = if owed.len() > 1 {
            format!(" and {} more", owed.len() - 1)
        } else {
            String::new()
        };
        format!(
            "Accept leaving finding {} ({}){rest} out of this PR?",
            first.finding_id, first.severity
        )
    } else {
        "Confirm that these review findings were wrongly raised?".into()
    };
    OperatorQuestion {
        text,
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume(confirm),
            OperatorChoiceOption::resume(reject),
        ]),
        explanation: decision_explanation(owed, titles),
    }
}

/// The refusal for a revision run that declares itself done or blocked without
/// the recognised confirm/overturn decision while the owner has a decision to
/// make, or `None` when nothing is owed (or when `outcome` is `Blocked` with
/// the recognised decision).
pub(crate) fn refuse_unconfirmed_finish(
    conn: &Connection,
    execution_id: &str,
    outcome: RunDoneOutcome,
    question: Option<&OperatorQuestion>,
) -> Result<Option<String>> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(None);
    }
    let (owed, titles) = owed_rejections(conn, &execution.work_item_id)?;
    if owed.is_empty() {
        return Ok(None);
    }
    let decision = build_decision_question(&owed, &titles);
    let (confirm, reject) = decision_choices(&owed);
    let explanation = decision.explanation;
    let question_text = decision.text;
    if outcome == RunDoneOutcome::Blocked
        && question.is_some_and(|question| matches_choices(question, (confirm, reject)))
    {
        return Ok(None);
    }
    let lead = match (outcome, question) {
        (RunDoneOutcome::Blocked, Some(_)) => {
            "the blocked question's choices do not match the required confirm/overturn decision \
             for rejected review findings (the exact choice labels are required so the owner's \
             answer is recorded). Submit the exact decision instead"
        }
        (RunDoneOutcome::Blocked, None) => {
            "you recorded finding dispositions that need the repo owner to confirm or reject them \
             (a scope disposition, a critical or high rejection, or a majority of findings rejected), so this run \
             cannot declare `blocked` without raising that decision"
        }
        _ => {
            "you recorded finding dispositions that need the repo owner to confirm or reject them \
             (a scope disposition, a critical or high rejection, or a majority of findings rejected), so this run \
             cannot finish yet. Declare it blocked with the decision instead"
        }
    };
    Ok(Some(format!(
        "{lead} — write the explanation to a file first:\n\n\
         {explanation}\n\n\
         \"$BOSS_BIN\" propose done --outcome blocked --summary \"<what you finished>\" \
         --question \"{question_text}\" \
         --answer-type multiple-choice --choices \"{confirm}\" \"{reject}\" \
         --dispositions resume resume --explanation-file <that file>"
    )))
}

/// After the worker's `blocked` declaration stored its question: when it is the
/// decision, link it to the rejections it covers.
pub(crate) fn link_question(
    tx: &Connection,
    execution_id: &str,
    question_id: &str,
    question: &OperatorQuestion,
) -> Result<()> {
    if !is_confirmation_decision(question) {
        return Ok(());
    }
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(());
    };
    tx.execute(
        &format!(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = ?1, updated_at = ?3
             WHERE work_item_id = ?2 AND {OWED}"
        ),
        params![question_id, execution.work_item_id, now_string()],
    )?;
    super::finding_decision::enqueue(tx, question_id, question)?;
    Ok(())
}

/// True when this execution never started a run: no `started_at`, not currently
/// live, and no `work_runs` row. A `ready` duplicate abandoned by the
/// double-spawn guard is this shape; a live worker whose `started_at` was
/// never stamped is not, because its status is still live.
fn execution_never_started_a_run(conn: &Connection, execution: &WorkExecution) -> Result<bool> {
    if execution.started_at.is_some() || execution.status.is_live() {
        return Ok(false);
    }
    let has_run: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_runs WHERE execution_id = ?1)",
        [&execution.id],
        |row| row.get(0),
    )?;
    Ok(!has_run)
}

/// Build and insert the engine-owned confirm/overturn `OperatorQuestion` when
/// `execution_id` ends without having raised it (e.g. crash, reap, nudge
/// breaker) while rejections are still owed, and link it to every owed row.
///
/// Returns `Some(question)` when a parkable question was opened. Parks the
/// work item as `blocked: awaiting_operator_answer` through the status-audit
/// ledger. Returns `None` when another execution for the same work item is
/// still live, or when this execution never started a run, so a redundant
/// duplicate cannot park the revision under a worker that is still going.
pub(crate) fn raise_engine_decision_in_tx(
    tx: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question_worker: Option<&super::stuck_report::QuestionWorkerObservation>,
) -> Result<Option<OperatorQuestion>> {
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(None);
    }
    if query_live_execution_for_work_item(tx, &execution.work_item_id)?.is_some_and(|live| live.id != execution.id) {
        return Ok(None);
    }
    if execution_never_started_a_run(tx, &execution)? {
        return Ok(None);
    }
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pr_review_finding_dispositions d
         JOIN operator_questions q ON q.id = d.confirmation_question_id
         WHERE d.work_item_id = ?1 AND d.owner_answer IS NULL AND q.status = 'open')",
        [&execution.work_item_id],
        |row| row.get(0),
    )?;
    if pending {
        return Ok(None);
    }
    let (owed, titles) = owed_rejections(tx, &execution.work_item_id)?;
    if owed.is_empty() {
        return Ok(None);
    }
    let Some(task) = query_task(tx, &execution.work_item_id)? else {
        return Ok(None);
    };
    let recovering_scope =
        task.status == TaskStatus::InReview && owed.iter().any(|r| r.disposition == boss_protocol::SCOPE_DISPOSITION);
    if task.deleted_at.is_some()
        || !(recovering_scope
            || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            || (task.status == TaskStatus::Blocked
                && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")))
    {
        return Ok(None);
    }
    let question = build_decision_question(&owed, &titles);
    // A historical completed revision must park before insertion: the
    // ordinary question writer deliberately refuses in-review items.
    if recovering_scope {
        crate::task_status_audit::execute(
            tx,
            "finding_confirmation",
            "engine",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer',
             autostart = 0, last_status_actor = 'engine', blocked_detail = ?3, updated_at = ?2 WHERE id = ?1",
            params![execution.work_item_id, now_string(), question.text],
        )?;
    }
    // Withdraw any stale open question on this item so the one-open-per-item
    // index never blocks raising the required confirmation decision.
    super::pr_flow::withdraw_questions(tx, &execution.work_item_id, "superseded_by_finding_confirmation")?;
    let super::pr_flow::QuestionInsertOutcome::Opened(question_id) = super::pr_flow::insert_question_with_liveness(
        tx,
        execution_id,
        if recovering_scope {
            RECOVERED_REVIEW_PROPOSAL
        } else {
            proposal_id
        },
        &question,
        question_worker,
        None,
    )?
    else {
        return Ok(None);
    };
    tx.execute(
        &format!(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = ?1, updated_at = ?3
             WHERE work_item_id = ?2 AND {OWED}"
        ),
        params![question_id, execution.work_item_id, now_string()],
    )?;
    super::finding_decision::enqueue(tx, &question_id, &question)?;
    crate::task_status_audit::execute(
        tx,
        "finding_confirmation",
        "engine",
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = 'awaiting_operator_answer',
             blocked_detail = ?2, autostart = 0, last_status_actor = 'engine', updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status IN ('active', 'todo', 'in_review')",
        params![execution.work_item_id, question.text.as_str(), now_string()],
    )?;
    Ok(Some(question))
}

/// Whether the choice accepts all dispositions covered by the decision.
pub(crate) fn is_confirm_answer(choice: &str) -> bool {
    matches!(choice, CONFIRM_SCOPE | CONFIRM_REJECTIONS | CONFIRM_MIXED)
}

/// Store the owner's answer on every disposition the decision covers.
pub(crate) fn record_answer(tx: &Connection, question_id: &str, choice: &str, now: &str) -> Result<()> {
    let answer = match choice {
        CONFIRM_REJECTIONS | CONFIRM_SCOPE | CONFIRM_MIXED => ANSWER_CONFIRMED,
        OVERTURN_REJECTIONS | REJECT_SCOPE | REJECT_MIXED => ANSWER_OVERTURNED,
        _ => return Ok(()),
    };
    tx.execute(
        "UPDATE pr_review_finding_dispositions
         SET owner_answer = ?2, owner_answered_at = ?3, updated_at = ?3
         WHERE confirmation_question_id = ?1 AND owner_answer IS NULL",
        params![question_id, answer, now],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::finding_dispositions::tests::{fixture_for_review, fixture_with_revision};
    use super::*;
    use boss_pr_review::{
        RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
        ReviewResult,
    };
    use boss_protocol::{
        FindingDisposition, FindingDispositionProposalPayload, OperatorAnswer, OperatorChoiceOption, ProposalKind,
        ProposalState, RunDoneOutcome, RunDoneProposalPayload,
    };

    pub(super) fn medium_findings(count: usize) -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "Several issues.".into(),
            revision_warranted: true,
            findings: (1..=count)
                .map(|n| {
                    ReviewFinding::builder()
                        .id(format!("f_{n}"))
                        .sources(vec!["claude_reviewer".into()])
                        .severity(ReviewFindingSeverity::Medium)
                        .category(ReviewFindingCategory::Tests)
                        .file("src/lib.rs")
                        .title(format!("Finding {n}"))
                        .detail("Detail.")
                        .confidence(ReviewFindingConfidence::Medium)
                        .build()
                })
                .collect(),
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    fn reject(db: &WorkDb, revision_id: &str, execution_id: &str, finding_id: &str) {
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: finding_id.into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: "src/lib.rs:42 already guards the empty case".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: &format!("reject-{finding_id}"),
        })
        .unwrap()
        .unwrap_or_else(|err| panic!("rejecting {finding_id} was refused: {err:?}"));
    }

    /// One high `deferred_scope` finding, `C1`, optionally carrying the
    /// structured request for a recorded scope disposition.
    fn high_deferred_scope(structured_resolution: bool) -> ReviewResult {
        let finding = ReviewFinding::builder()
            .id("C1")
            .sources(vec!["claude_reviewer".into()])
            .severity(ReviewFindingSeverity::High)
            .category(ReviewFindingCategory::DeferredScope)
            .file("src/lib.rs")
            .title("Case left without a hunk")
            .detail("Record that the work was handled by an earlier PR.")
            .confidence(ReviewFindingConfidence::High);
        let finding = if structured_resolution {
            finding
                .required_resolution(ReviewFindingResolution::ScopeDisposition)
                .resolution_rationale("The hunk already landed in mono#3780")
                .build()
        } else {
            finding.build()
        };
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "One deferral.".into(),
            revision_warranted: true,
            findings: vec![finding],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    pub(super) fn dispose(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        finding_id: &str,
        disposition: FindingDisposition,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: finding_id.into(),
            disposition,
            evidence: "`git log` shows mono#3780 landed the hunk at src/lib.rs:42".into(),
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: &format!("dispose-{finding_id}-{}", disposition.as_str()),
        })
        .unwrap()
        .map(|_| ())
        .map_err(|err| err.message)
    }

    pub(super) fn run_done(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        outcome: RunDoneOutcome,
        question: Option<OperatorQuestion>,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome,
            summary: "Rejected the findings with evidence.".into(),
            question,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: &format!("done-{}", outcome.as_str()),
        })
        .unwrap()
        .map_err(|err| err.message)
        .and_then(|outcome| match outcome.proposal.state {
            ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
            _ => Ok(()),
        })
    }

    fn decision() -> OperatorQuestion {
        OperatorQuestion {
            text: "Confirm that these review findings were wrongly raised?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume(CONFIRM_REJECTIONS),
                OperatorChoiceOption::resume(OVERTURN_REJECTIONS),
            ]),
            explanation: "Context:\nThe revision rejected findings.\nRecommendation:\nI recommend Confirm.".into(),
        }
    }

    pub(super) fn triggered(db: &WorkDb, revision_id: &str) -> Vec<(String, bool)> {
        db.list_finding_dispositions_for_work_item(revision_id)
            .unwrap()
            .into_iter()
            .map(|row| (row.finding_id, row.triggered_confirmation))
            .collect()
    }

    #[test]
    fn scope_disposition_requires_owner_confirmation() {
        for choice in [CONFIRM_SCOPE, REJECT_SCOPE] {
            let mut review = high_deferred_scope(true);
            review.findings[0].severity = ReviewFindingSeverity::Medium;
            let (db, revision_id, execution_id, _) = fixture_for_review("scope-owner", &review);
            dispose(
                &db,
                &revision_id,
                &execution_id,
                "C1",
                FindingDisposition::ScopeDisposition,
            )
            .unwrap();
            assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
            let refusal = run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
                .expect_err("scope decisions cannot bypass the owner");
            assert!(
                refusal.contains(CONFIRM_SCOPE) && refusal.contains(REJECT_SCOPE),
                "{refusal}"
            );

            let wrong_question = run_done_with_key(
                &db,
                &revision_id,
                &execution_id,
                RunDoneOutcome::Blocked,
                Some(decision()),
                "scope-wrong-question",
            )
            .expect_err("scope confirmation must ask about scope, not claim the finding is wrong");
            assert!(wrong_question.contains(CONFIRM_SCOPE), "{wrong_question}");

            // Reproduce rows left by an older engine: review finished, scope
            // recorded without a confirmation, no question or attention.
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 0",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&execution_id],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
                .unwrap();
            drop(conn);
            db.reconcile_stale_attention_signals().unwrap();
            db.reconcile_stale_attention_signals().unwrap();
            for pending in db.prepare_finding_decisions().unwrap() {
                // A failed prose call restores the evidence-bearing original.
                assert!(db.finish_finding_decision(&pending, &pending.original).unwrap());
            }
            let questions = db.list_operator_questions(&revision_id).unwrap();
            assert_eq!(questions.len(), 1, "reconciliation is idempotent");
            let question = &questions[0].question;
            assert!(question.text.contains("C1 (medium)"), "{}", question.text);
            assert!(question.explanation.contains("Evidence:"));
            assert!(question.explanation.contains(&review.findings[0].detail));
            let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
            let tree = db.get_work_tree(&task.product_id).unwrap();
            let root = tree
                .chores
                .iter()
                .find(|t| Some(&t.id) == task.parent_task_id.as_ref())
                .unwrap();
            assert_eq!(
                root.navigator.as_ref().unwrap().root.as_ref().unwrap().section,
                boss_protocol::NavigatorSection::NeedsAttention
            );
            assert_eq!(
                root.navigator.as_ref().unwrap().root.as_ref().unwrap().reason_label,
                question.text
            );
            assert_ne!(root.review_section, Some(boss_protocol::ReviewSection::AiReview));

            db.answer_operator_question(&question.id, OperatorAnswer::MultipleChoice { value: choice.into() })
                .unwrap();
            let row = &db.list_finding_dispositions_for_work_item(&revision_id).unwrap()[0];
            assert_eq!(
                row.owner_answer.as_deref(),
                Some(if choice == CONFIRM_SCOPE {
                    ANSWER_CONFIRMED
                } else {
                    ANSWER_OVERTURNED
                })
            );
            let task = query_task(&db.connect().unwrap(), &revision_id).unwrap().unwrap();
            assert_eq!(
                task.status,
                if choice == CONFIRM_SCOPE {
                    TaskStatus::InReview
                } else {
                    TaskStatus::Todo
                },
                "confirm restores a delivered revision; reject resumes the fix"
            );
            assert!(task.description.contains(choice));
            let tree = db.get_work_tree(&task.product_id).unwrap();
            let root = tree
                .chores
                .iter()
                .find(|t| Some(&t.id) == task.parent_task_id.as_ref())
                .unwrap();
            assert_ne!(
                root.navigator.as_ref().unwrap().root.as_ref().unwrap().section,
                boss_protocol::NavigatorSection::NeedsAttention
            );
            db.reconcile_stale_attention_signals().unwrap();
            assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
        }
    }

    #[test]
    fn high_deferred_scope_finding_without_the_structured_field_still_gates_an_already_handled_rejection() {
        let (db, revision_id, execution_id, _) = fixture_for_review("unstructured", &high_deferred_scope(false));

        let refused = dispose(
            &db,
            &revision_id,
            &execution_id,
            "C1",
            FindingDisposition::ScopeDisposition,
        )
        .expect_err("a finding that does not ask for a resolution cannot be dismissed as one");
        assert!(refused.contains("does not ask for a scope disposition"), "{refused}");
        assert!(
            db.list_finding_dispositions_for_work_item(&revision_id)
                .unwrap()
                .is_empty()
        );

        dispose(
            &db,
            &revision_id,
            &execution_id,
            "C1",
            FindingDisposition::AlreadyHandled,
        )
        .unwrap();
        assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
        let refusal = run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
            .expect_err("a rejected high finding still needs the owner");
        assert!(
            refusal.contains(CONFIRM_REJECTIONS) && refusal.contains(OVERTURN_REJECTIONS),
            "{refusal}"
        );
    }

    #[test]
    fn rejected_premise_on_a_high_finding_still_gates_even_when_it_asked_for_a_disposition() {
        let (db, revision_id, execution_id, _) = fixture_for_review("premise", &high_deferred_scope(true));
        dispose(
            &db,
            &revision_id,
            &execution_id,
            "C1",
            FindingDisposition::RejectedPremise,
        )
        .unwrap();

        assert_eq!(triggered(&db, &revision_id), vec![("C1".into(), true)]);
        run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
            .expect_err("disputing a high finding is a rejection and needs the owner");
        run_done(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
        )
        .expect("the confirm/overturn decision is still accepted");
    }

    #[test]
    fn resolutions_do_not_count_toward_the_majority_threshold() {
        let (db, revision_id, execution_id, _) = fixture_for_review("majority-resolved", &medium_findings(3));
        // `medium_findings` carries no structured request, so reject the one
        // finding and show a recorded resolution row cannot add to the count.
        reject(&db, &revision_id, &execution_id, "f_1");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO pr_review_finding_dispositions
                     (id, proposal_id, work_item_id, review_round, finding_id, severity,
                      disposition, evidence, triggered_confirmation, created_at, updated_at)
                 VALUES ('fdp_r', 'prop_r', ?1, 0, 'f_2', 'medium', 'scope_disposition',
                         'src/lib.rs:1', 0, '1', '1')",
                [&revision_id],
            )
            .unwrap();
            evaluate_trigger(&conn, &revision_id, 3, &ReviewFindingSeverity::Medium).unwrap();
        }
        let mut rows = triggered(&db, &revision_id);
        rows.sort();
        assert_eq!(
            rows,
            vec![("f_1".into(), false), ("f_2".into(), false)],
            "one rejection of three is not a majority, and the resolution is not a rejection"
        );
    }

    #[test]
    fn rejecting_half_or_fewer_of_the_findings_is_recorded_without_asking() {
        let (db, revision_id, execution_id, _) = fixture_for_review("half", &medium_findings(4));
        reject(&db, &revision_id, &execution_id, "f_1");
        reject(&db, &revision_id, &execution_id, "f_2");

        assert_eq!(
            triggered(&db, &revision_id),
            vec![("f_1".into(), false), ("f_2".into(), false)],
            "two of four is exactly half, not more than half"
        );
        run_done(&db, &revision_id, &execution_id, RunDoneOutcome::Delivered, None)
            .expect("a revision that owes no decision can finish");
    }

    #[test]
    fn rejecting_more_than_half_marks_every_rejection_and_blocks_finishing_until_asked() {
        let (db, revision_id, execution_id, _) = fixture_for_review("majority", &medium_findings(3));
        reject(&db, &revision_id, &execution_id, "f_1");
        assert_eq!(triggered(&db, &revision_id), vec![("f_1".into(), false)]);
        reject(&db, &revision_id, &execution_id, "f_2");
        assert_eq!(
            triggered(&db, &revision_id),
            vec![("f_1".into(), true), ("f_2".into(), true)],
            "crossing the threshold marks the earlier rejection too: one decision covers them all"
        );

        for outcome in [RunDoneOutcome::Delivered, RunDoneOutcome::NoChangesNeeded] {
            let refusal = run_done(&db, &revision_id, &execution_id, outcome, None)
                .expect_err("a revision owing a decision cannot finish");
            assert!(
                refusal.contains(CONFIRM_REJECTIONS) && refusal.contains(OVERTURN_REJECTIONS),
                "{refusal}"
            );
            assert!(refusal.contains("--outcome blocked"), "{refusal}");
        }
        run_done(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
        )
        .expect("declaring blocked with the decision is the way out");

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
        assert!(
            rows.iter()
                .all(|row| row.confirmation_question_id.as_deref() == Some(question_id.as_str())),
            "the question must be linked to every rejection it covers: {rows:?}"
        );
    }

    #[test]
    fn rejecting_a_high_severity_finding_needs_the_owner_even_when_it_is_the_only_one() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("high");
        reject(&db, &revision_id, &execution_id, "f_2");
        assert_eq!(
            triggered(&db, &revision_id),
            vec![("f_2".into(), false)],
            "a medium finding is one of two: half, not more"
        );
        reject(&db, &revision_id, &execution_id, "f_1");
        assert_eq!(
            triggered(&db, &revision_id),
            vec![("f_2".into(), true), ("f_1".into(), true)]
        );
    }

    #[test]
    fn the_owners_answer_is_recorded_on_every_rejection_and_an_overturned_one_cannot_be_rejected_again() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("overturn");
        reject(&db, &revision_id, &execution_id, "f_1");
        run_done(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
        )
        .unwrap();
        db.record_worker_awaiting_operator_answer(&execution_id, "needs the owner", &decision())
            .unwrap();
        let question_id = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();

        db.answer_operator_question(
            &question_id,
            OperatorAnswer::MultipleChoice {
                value: OVERTURN_REJECTIONS.into(),
            },
        )
        .unwrap();

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].owner_answer.as_deref(), Some(ANSWER_OVERTURNED));
        assert!(
            rows[0].owner_answered_at.is_some(),
            "the answer is stored with its timestamp"
        );

        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "f_1".into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: "src/lib.rs:42 guards it".into(),
        })
        .unwrap();
        let err = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: "again",
            })
            .unwrap()
            .expect_err("an overturned rejection cannot be repeated");
        assert!(err.message.contains("overturned"), "{}", err.message);
    }

    fn run_done_with_key(
        db: &WorkDb,
        revision_id: &str,
        execution_id: &str,
        outcome: RunDoneOutcome,
        question: Option<OperatorQuestion>,
        key: &str,
    ) -> std::result::Result<(), String> {
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome,
            summary: "Rejected the findings with evidence.".into(),
            question,
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id,
            work_item_id: revision_id,
            kind: ProposalKind::RunDone,
            payload_json: &payload,
            idempotency_key: key,
        })
        .unwrap()
        .map_err(|err| err.message)
        .and_then(|outcome| match outcome.proposal.state {
            ProposalState::Rejected => Err(outcome.proposal.decision_reason.unwrap_or_default()),
            _ => Ok(()),
        })
    }

    #[test]
    fn threshold_crossed_then_worker_ends_without_done_raises_engine_decision_and_records_answer() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("crash-raises");
        reject(&db, &revision_id, &execution_id, "f_1");

        // The nudge breaker ends the worker without a done declaration.
        db.record_worker_failure_with_basis(
            &execution_id,
            "worker exited unexpectedly",
            boss_protocol::WorkerFailureBasis::NudgeBreaker,
        )
        .unwrap();

        let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
            panic!("expected revision task");
        };
        assert_eq!(task.status, TaskStatus::Blocked);
        assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        assert_eq!(
            task.blocked_detail.as_deref(),
            Some("Confirm that these review findings were wrongly raised?"),
            "raising the decision already parks; the worker-failure path must not fold the explanation into blocked_detail"
        );

        let questions = db.list_operator_questions(&revision_id).unwrap();
        assert_eq!(questions.len(), 1, "engine must raise one open decision: {questions:?}");
        assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
        for pending in db.prepare_finding_decisions().unwrap() {
            assert!(db.finish_finding_decision(&pending, &pending.original).unwrap());
        }
        let stored_q = db
            .execution_operator_question(&execution_id)
            .unwrap()
            .expect("execution_operator_question must surface the engine-raised decision");
        assert!(is_confirmation_decision(&stored_q));
        assert!(
            stored_q.explanation.contains("Missing null guard"),
            "decision must name the finding title: {}",
            stored_q.explanation
        );
        assert!(
            stored_q
                .explanation
                .contains("src/lib.rs:42 already guards the empty case"),
            "decision must include the worker's evidence: {}",
            stored_q.explanation
        );
        assert!(
            stored_q.explanation.contains(DECISION_RECOMMENDATION),
            "decision must not presume Confirm: {}",
            stored_q.explanation
        );
        assert!(
            !stored_q
                .explanation
                .contains("I recommend Confirm because the evidence recorded with each rejection"),
            "canned Confirm recommendation must be gone: {}",
            stored_q.explanation
        );

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(
            rows[0].confirmation_question_id.as_deref(),
            Some(questions[0].question.id.as_str())
        );

        db.answer_operator_question(
            &questions[0].question.id,
            OperatorAnswer::MultipleChoice {
                value: CONFIRM_REJECTIONS.into(),
            },
        )
        .unwrap();
        let answered = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(answered[0].owner_answer.as_deref(), Some(ANSWER_CONFIRMED));
        assert!(answered[0].owner_answered_at.is_some());
    }

    #[test]
    fn unrelated_blocked_declaration_and_mismatched_choice_labels_are_refused() {
        let (db, revision_id, execution_id, _) = fixture_with_revision("refuse-bad-blocked");
        reject(&db, &revision_id, &execution_id, "f_1");

        // Bare `blocked` with no question is refused.
        let bare = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            None,
            "blocked-bare",
        )
        .expect_err("unrelated blocked without question must be refused while rejections are owed");
        assert!(bare.contains(CONFIRM_REJECTIONS), "{bare}");

        // `blocked` with an unrelated Yes/No question is refused.
        let unrelated_q = OperatorQuestion {
            text: "Should I bump the timeout?".into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nTimeout hit.\nYes:\nBump it.\nNo:\nLeave it.\nRecommendation:\nYes.".into(),
        };
        let unrelated = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(unrelated_q),
            "blocked-unrelated",
        )
        .expect_err("unrelated question must be refused while rejections are owed");
        assert!(unrelated.contains(CONFIRM_REJECTIONS), "{unrelated}");

        // `blocked` with paraphrased / mismatched choice labels is refused so the answer cannot be lost.
        let paraphrased_q = OperatorQuestion {
            text: "Confirm rejections?".into(),
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Accept rejections"),
                OperatorChoiceOption::resume("Fix them instead"),
            ]),
            explanation: "Context:\nParaphrased.\nRecommendation:\nAccept.".into(),
        };
        let mismatched = run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(paraphrased_q),
            "blocked-paraphrased",
        )
        .expect_err("mismatched choice labels must be refused");
        assert!(mismatched.contains(CONFIRM_REJECTIONS), "{mismatched}");
        assert!(db.list_operator_questions(&revision_id).unwrap().is_empty());

        // Exact decision is accepted and linked.
        run_done_with_key(
            &db,
            &revision_id,
            &execution_id,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "blocked-exact",
        )
        .expect("exact decision must be accepted");
        assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
    }

    #[test]
    fn pending_decision_cannot_be_superseded_by_other_declarations() {
        let (db, task, execution, _) = fixture_with_revision("pending-guard");
        reject(&db, &task, &execution, "f_1");
        run_done_with_key(
            &db,
            &task,
            &execution,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "confirm",
        )
        .unwrap();
        for (key, outcome, question) in [
            ("delivered", RunDoneOutcome::Delivered, None),
            ("no-change", RunDoneOutcome::NoChangesNeeded, None),
            (
                "unrelated",
                RunDoneOutcome::Blocked,
                Some(OperatorQuestion {
                    text: "Change timeout?".into(),
                    answer_type: OperatorAnswerType::YesNo,
                    explanation: "Context: timeout".into(),
                }),
            ),
        ] {
            assert!(run_done_with_key(&db, &task, &execution, outcome, question, key).is_err());
            assert_eq!(
                db.list_operator_questions(&task).unwrap()[0].status,
                boss_protocol::OperatorQuestionStatus::Open
            );
        }
    }

    #[test]
    fn crash_and_driver_fatal_raise_confirmation() {
        for fatal in [false, true] {
            let (db, task, execution, _) = fixture_with_revision(if fatal { "driver-fatal" } else { "orphan" });
            reject(&db, &task, &execution, "f_1");
            if fatal {
                db.fail_pane_parked_execution(&execution, "fatal").unwrap();
            } else {
                db.mark_execution_orphaned(&execution, "dead").unwrap();
            }
            let WorkItem::Task(task_row) = db.get_work_item(&task).unwrap() else {
                panic!("task");
            };
            assert_eq!(task_row.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
            assert_eq!(
                db.list_operator_questions(&task).unwrap()[0].status,
                boss_protocol::OperatorQuestionStatus::Open
            );
        }
    }

    #[test]
    fn nonparkable_task_keeps_existing_question() {
        let (db, task, execution, _) = fixture_with_revision("nonparkable");
        reject(&db, &task, &execution, "f_1");
        run_done_with_key(
            &db,
            &task,
            &execution,
            RunDoneOutcome::Blocked,
            Some(decision()),
            "confirm",
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = NULL WHERE work_item_id = ?1",
            [&task],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task])
            .unwrap();
        // Model an existing open decision on a non-parkable task.
        conn.execute(
            "UPDATE operator_questions SET status = 'open', withdrawn_reason = NULL WHERE work_item_id = ?1",
            [&task],
        )
        .unwrap();

        assert!(
            raise_engine_decision_in_tx(&conn, &execution, "engine:test", None)
                .unwrap()
                .is_none()
        );
        drop(conn);
        assert_eq!(
            db.list_operator_questions(&task).unwrap()[0].status,
            boss_protocol::OperatorQuestionStatus::Open
        );
    }

    fn two_high_findings() -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "Two high issues.".into(),
            revision_warranted: true,
            findings: ["f_1", "f_2"]
                .into_iter()
                .map(|id| {
                    ReviewFinding::builder()
                        .id(id)
                        .sources(vec!["claude_reviewer".into()])
                        .severity(ReviewFindingSeverity::High)
                        .category(ReviewFindingCategory::Correctness)
                        .file("src/lib.rs")
                        .title(format!("High {id}"))
                        .detail("Detail.")
                        .confidence(ReviewFindingConfidence::High)
                        .build()
                })
                .collect(),
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    #[test]
    fn new_high_rejection_after_confirm_or_overturn_triggers_a_fresh_decision() {
        for (tag, first_choice, expected_first_answer) in [
            ("after-confirm", CONFIRM_REJECTIONS, ANSWER_CONFIRMED),
            ("after-overturn", OVERTURN_REJECTIONS, ANSWER_OVERTURNED),
        ] {
            let (db, revision_id, exec1, _) = fixture_for_review(tag, &two_high_findings());
            reject(&db, &revision_id, &exec1, "f_1");
            run_done_with_key(
                &db,
                &revision_id,
                &exec1,
                RunDoneOutcome::Blocked,
                Some(decision()),
                "done-1",
            )
            .unwrap();
            db.record_worker_awaiting_operator_answer(&exec1, "needs owner", &decision())
                .unwrap();
            let q1 = db.list_operator_questions(&revision_id).unwrap()[0].question.id.clone();
            db.answer_operator_question(
                &q1,
                OperatorAnswer::MultipleChoice {
                    value: first_choice.into(),
                },
            )
            .unwrap();

            // Simulate the resumed revision execution running and rejecting a second high finding.
            let exec2 = next_id("exec");
            {
                let conn = db.connect().unwrap();
                conn.execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&revision_id])
                    .unwrap();
                conn.execute(
                    "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                     VALUES (?1, ?2, 'revision_implementation', 'running', 'https://github.com/org/repo', ?3)",
                    params![&exec2, &revision_id, now_string()],
                )
                .unwrap();
            }

            reject(&db, &revision_id, &exec2, "f_2");
            let refusal = run_done_with_key(
                &db,
                &revision_id,
                &exec2,
                RunDoneOutcome::Delivered,
                None,
                "done-2-delivered",
            )
            .expect_err("a new high rejection after prior decision must still require owner confirmation");
            assert!(refusal.contains("f_2"), "{refusal}");
            assert!(
                !refusal.contains("f_1"),
                "already-answered f_1 must not be re-asked: {refusal}"
            );

            run_done_with_key(
                &db,
                &revision_id,
                &exec2,
                RunDoneOutcome::Blocked,
                Some(decision()),
                "done-2-blocked",
            )
            .unwrap();
            let questions = db.list_operator_questions(&revision_id).unwrap();
            assert_eq!(questions.len(), 2, "must have two distinct decisions");
            let q2 = &questions[1].question.id;
            let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].finding_id, "f_1");
            assert_eq!(rows[0].confirmation_question_id.as_deref(), Some(q1.as_str()));
            assert_eq!(rows[0].owner_answer.as_deref(), Some(expected_first_answer));
            assert_eq!(rows[1].finding_id, "f_2");
            assert_eq!(rows[1].confirmation_question_id.as_deref(), Some(q2.as_str()));
            assert_eq!(rows[1].owner_answer, None);
        }
    }

    #[test]
    fn mark_execution_redundant_beside_live_worker_does_not_raise_decision() {
        let (db, revision_id, live_id, _) = fixture_with_revision("redundant-sibling");
        reject(&db, &revision_id, &live_id, "f_1");

        let sibling = next_id("exec");
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES (?1, ?2, 'revision_implementation', 'ready', 'https://github.com/org/repo', ?3)",
                params![&sibling, &revision_id, now_string()],
            )
            .unwrap();
        }
        db.mark_execution_redundant(&sibling).unwrap();

        let WorkItem::Task(task) = db.get_work_item(&revision_id).unwrap() else {
            panic!("expected revision task");
        };
        assert_eq!(task.status, TaskStatus::Active);
        assert!(
            task.blocked_reason.is_none(),
            "redundant duplicate must not park the live revision: {:?}",
            task.blocked_reason
        );
        assert!(
            db.list_operator_questions(&revision_id).unwrap().is_empty(),
            "redundant duplicate must not open a decision under the live worker"
        );

        run_done(&db, &revision_id, &live_id, RunDoneOutcome::Blocked, Some(decision()))
            .expect("the live worker's blocked-with-decision declaration must succeed");
        assert_eq!(db.list_operator_questions(&revision_id).unwrap().len(), 1);
    }
}

#[cfg(test)]
#[path = "finding_confirmation_regression_tests.rs"]
mod regression_tests;
