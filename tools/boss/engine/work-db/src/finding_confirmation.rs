//! The decision raised for the repo owner when a revision worker rejects too
//! many review findings, or a severe one.
//!
//! A rejection is recorded without asking (see [`super::finding_dispositions`]).
//! Two things make it need the owner: more than half of the revision's findings
//! are rejected, or any critical or high finding is. Either marks the work
//! item's rejections `triggered_confirmation`; the owner is then asked once,
//! for all of them together.
//!
//! The question is an ordinary multiple-choice operator question, so it shows
//! on the board's decision surface and parks and resumes the item like any
//! other. It is raised by the worker's own `blocked` declaration. The engine
//! refuses the worker's `delivered` / `no-changes-needed` declaration while a
//! decision is owed ([`refuse_unconfirmed_finish`]) and spells out the exact
//! command, so the decision cannot be skipped. The answer is written back onto
//! the rejections ([`record_answer`]), where `boss report findings` reads it.

use super::*;
use boss_pr_review::ReviewFindingSeverity;
use boss_protocol::{ExecutionKind, OperatorAnswerType, OperatorQuestion};

pub(crate) const MIGRATION_ID: &str = "20261130_1900_finding_disposition_confirmation_question";

/// The two choices of the decision, in the order the card shows them. Both
/// resume the revision; the recorded answer in its brief says which was chosen.
pub const CONFIRM_REJECTIONS: &str = "Confirm: the rejections stand";
pub const OVERTURN_REJECTIONS: &str = "Overturn: fix the rejected findings";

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

/// After a rejection of a finding of `severity` is stored: mark the work item's
/// rejections as needing the owner when the threshold is crossed.
///
/// One decision per revision. Once one has been marked, a later rejection joins
/// it only while it has not been raised yet; after that, rejections are
/// recorded without asking again.
pub(crate) fn evaluate_trigger(
    tx: &Connection,
    work_item_id: &str,
    findings_total: usize,
    severity: &ReviewFindingSeverity,
) -> Result<()> {
    let rejected: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT finding_id) FROM pr_review_finding_dispositions WHERE work_item_id = ?1",
        [work_item_id],
        |row| row.get(0),
    )?;
    let (flagged, unraised): (bool, bool) = tx.query_row(
        "SELECT COALESCE(MAX(triggered_confirmation), 0),
                COALESCE(MAX(triggered_confirmation = 1 AND confirmation_question_id IS NULL), 0)
         FROM pr_review_finding_dispositions WHERE work_item_id = ?1",
        [work_item_id],
        |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, i64>(1)? != 0)),
    )?;
    let crossed = is_high_severity(severity) || is_majority(usize::try_from(rejected)?, findings_total);
    if (!flagged && crossed) || (flagged && unraised) {
        tx.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1, updated_at = ?2
             WHERE work_item_id = ?1 AND triggered_confirmation = 0",
            params![work_item_id, now_string()],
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

const OWED: &str = "triggered_confirmation = 1 AND owner_answer IS NULL
    AND (confirmation_question_id IS NULL
         OR confirmation_question_id IN (SELECT id FROM operator_questions WHERE status = 'withdrawn'))";

/// A rejection the owner still has to rule on.
struct OwedRejection {
    finding_id: String,
    severity: String,
    disposition: String,
}

fn owed_rejections(conn: &Connection, work_item_id: &str) -> Result<Vec<OwedRejection>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT finding_id, severity, disposition FROM pr_review_finding_dispositions
         WHERE work_item_id = ?1 AND {OWED} ORDER BY created_at, id"
    ))?;
    let rows = stmt.query_map([work_item_id], |row| {
        Ok(OwedRejection {
            finding_id: row.get(0)?,
            severity: row.get(1)?,
            disposition: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The refusal for a revision run that declares itself finished while the
/// owner has a decision to make, or `None` when nothing is owed. The text is
/// the worker's instructions for raising the decision.
pub(crate) fn refuse_unconfirmed_finish(
    conn: &Connection,
    execution_id: &str,
    outcome: &str,
) -> Result<Option<String>> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(None);
    };
    if execution.kind != ExecutionKind::RevisionImplementation {
        return Ok(None);
    }
    let owed = owed_rejections(conn, &execution.work_item_id)?;
    if owed.is_empty() {
        return Ok(None);
    }
    let list = owed
        .iter()
        .map(|r| format!("- {} ({}, {})", r.finding_id, r.severity, r.disposition))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(format!(
        "you rejected review findings that need the repo owner to confirm or overturn them \
         (more than half of this revision's findings, or a critical or high one), so this run cannot \
         finish as `{outcome}` yet. Declare it blocked with the decision instead — write the explanation \
         to a file first:\n\n\
         Context:\nThis revision rejected review findings as wrong, with evidence, and the repo owner \
         has to confirm that. The rejections are listed under Details.\n\
         {CONFIRM_REJECTIONS}: the rejections stand and the revision is finished without changing code for them.\n\
         {OVERTURN_REJECTIONS}: the revision is restarted and fixes those findings.\n\
         Recommendation:\nI recommend Confirm because the evidence recorded with each rejection shows the \
         finding's premise is false.\n\
         Details:\n{list}\n\n\
         \"$BOSS_BIN\" propose done --outcome blocked --summary \"<what you finished>\" \
         --question \"Confirm that these review findings were wrongly raised?\" \
         --answer-type multiple-choice --choices \"{CONFIRM_REJECTIONS}\" \"{OVERTURN_REJECTIONS}\" \
         --dispositions resume resume --explanation-file <that file>"
    )))
}

/// After the worker's `blocked` declaration stored its question: when it is the
/// decision, link it to the rejections it covers.
pub(crate) fn link_question(tx: &Connection, execution_id: &str, question: &OperatorQuestion) -> Result<()> {
    let OperatorAnswerType::MultipleChoice { choices, .. } = &question.answer_type else {
        return Ok(());
    };
    let is_decision = choices.len() == 2
        && choices.iter().any(|c| c == CONFIRM_REJECTIONS)
        && choices.iter().any(|c| c == OVERTURN_REJECTIONS);
    if !is_decision {
        return Ok(());
    }
    let Some(execution) = query_execution(tx, execution_id)? else {
        return Ok(());
    };
    let Some(question_id) = tx
        .query_row(
            "SELECT id FROM operator_questions WHERE execution_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
            [execution_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    tx.execute(
        &format!(
            "UPDATE pr_review_finding_dispositions SET confirmation_question_id = ?1, updated_at = ?3
             WHERE work_item_id = ?2 AND {OWED}"
        ),
        params![question_id, execution.work_item_id, now_string()],
    )?;
    Ok(())
}

/// Store the owner's answer to a decision on every rejection it covers. Any
/// other question matches nothing.
pub(crate) fn record_answer(tx: &Connection, question_id: &str, choice: &str, now: &str) -> Result<()> {
    let answer = match choice {
        CONFIRM_REJECTIONS => ANSWER_CONFIRMED,
        OVERTURN_REJECTIONS => ANSWER_OVERTURNED,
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
        RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewResult,
    };
    use boss_protocol::{
        FindingDisposition, FindingDispositionProposalPayload, OperatorAnswer, OperatorChoiceOption, ProposalKind,
        ProposalState, RunDoneOutcome, RunDoneProposalPayload,
    };

    fn medium_findings(count: usize) -> ReviewResult {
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

    fn run_done(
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

    fn triggered(db: &WorkDb, revision_id: &str) -> Vec<(String, bool)> {
        db.list_finding_dispositions_for_work_item(revision_id)
            .unwrap()
            .into_iter()
            .map(|row| (row.finding_id, row.triggered_confirmation))
            .collect()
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
}
