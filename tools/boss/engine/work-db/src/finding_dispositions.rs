//! Durable per-finding dispositions recorded when a revision worker rejects an
//! automated-review finding with checkable evidence.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::proposal_apply::{ApplyDecision, ApplyOutcome};
use super::*;
use crate::event_publish::PendingEvents;
use boss_protocol::{FindingDisposition, FindingDispositionProposalPayload};

pub(crate) const MIGRATION_ID: &str = "20261130_1510_pr_review_finding_dispositions";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_review_finding_dispositions (
             id                     TEXT PRIMARY KEY,
             proposal_id            TEXT NOT NULL,
             work_item_id           TEXT NOT NULL,
             pr_url                 TEXT,
             review_round           INTEGER NOT NULL DEFAULT 0,
             finding_id             TEXT NOT NULL,
             severity               TEXT NOT NULL,
             reviewer_sources_json  TEXT NOT NULL DEFAULT '[]',
             disposition            TEXT NOT NULL,
             evidence               TEXT NOT NULL,
             triggered_confirmation INTEGER NOT NULL DEFAULT 0,
             owner_answer           TEXT,
             owner_answered_at      TEXT,
             created_at             TEXT NOT NULL,
             updated_at             TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS pr_review_finding_dispositions_work_item_idx
             ON pr_review_finding_dispositions(work_item_id, created_at);
         CREATE INDEX IF NOT EXISTS pr_review_finding_dispositions_pr_round_idx
             ON pr_review_finding_dispositions(pr_url, review_round, finding_id);
         CREATE UNIQUE INDEX IF NOT EXISTS pr_review_finding_dispositions_proposal_uidx
             ON pr_review_finding_dispositions(proposal_id);",
    )?;
    Ok(())
}

/// One stored row from `pr_review_finding_dispositions`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FindingDispositionRecord {
    pub id: String,
    pub proposal_id: String,
    pub work_item_id: String,
    pub pr_url: Option<String>,
    pub review_round: i64,
    pub finding_id: String,
    pub severity: String,
    pub reviewer_sources: Vec<String>,
    pub disposition: FindingDisposition,
    pub evidence: String,
    pub triggered_confirmation: bool,
    /// The operator question that asks the repo owner to confirm or overturn
    /// this rejection, once it has been raised.
    pub confirmation_question_id: Option<String>,
    pub owner_answer: Option<String>,
    pub owner_answered_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

const SELECT_FINDING_DISPOSITION: &str = "SELECT id, proposal_id, work_item_id, pr_url, review_round,
            finding_id, severity, reviewer_sources_json, disposition, evidence,
            triggered_confirmation, owner_answer, owner_answered_at, created_at, updated_at,
            confirmation_question_id
     FROM pr_review_finding_dispositions";

fn map_finding_disposition(row: &Row<'_>) -> rusqlite::Result<FindingDispositionRecord> {
    let sources_json: String = row.get(7)?;
    let reviewer_sources: Vec<String> = serde_json::from_str(&sources_json)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, err.into()))?;
    let disposition_raw: String = row.get(8)?;
    let disposition: FindingDisposition = disposition_raw
        .parse()
        .map_err(|err: String| rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, err.into()))?;
    let triggered_confirmation_raw: i64 = row.get(10)?;

    Ok(FindingDispositionRecord {
        id: row.get(0)?,
        proposal_id: row.get(1)?,
        work_item_id: row.get(2)?,
        pr_url: row.get(3)?,
        review_round: row.get(4)?,
        finding_id: row.get(5)?,
        severity: row.get(6)?,
        reviewer_sources,
        disposition,
        evidence: row.get(9)?,
        triggered_confirmation: triggered_confirmation_raw != 0,
        owner_answer: row.get(11)?,
        owner_answered_at: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        confirmation_question_id: row.get(15)?,
    })
}

/// Apply a `finding_disposition` proposal inside the submission transaction.
///
/// Verifies that `payload.finding_id` is listed in the calling revision's own
/// description (`parse_revision_findings`). A `scope_disposition` is accepted
/// only for a finding whose description lists that `Required resolution`, and
/// only when the evidence cites the PR, commit, or `file:line` named in the
/// finding's `Resolution rationale`; it is stored as a resolution requiring
/// owner confirmation. Unrelated checkable evidence is refused so a real
/// disagreement stays on the rejection path. When the finding id is absent or
/// the disposition is not allowed, returns `ApplyDecision::Rejected(...)`,
/// which `submit_worker_proposal` converts into a synchronous refusal without
/// storing any row.
pub(super) fn apply_finding_disposition(
    tx: &Transaction<'_>,
    execution_id: &str,
    payload_json: &str,
    proposal_id: &str,
) -> Result<ApplyDecision> {
    let payload: FindingDispositionProposalPayload = serde_json::from_str(payload_json)?;

    let work_item_id: String = tx.query_row(
        "SELECT work_item_id FROM work_executions WHERE id = ?1",
        params![execution_id],
        |row| row.get(0),
    )?;
    let Some(task) = query_task(tx, &work_item_id)? else {
        return Ok(ApplyDecision::Rejected(format!(
            "execution `{execution_id}` is not attached to a task with review findings"
        )));
    };

    let parsed_findings = boss_pr_review::parse_revision_findings(&task.description);
    let Some(matched) = parsed_findings.iter().find(|f| f.id == payload.finding_id) else {
        return Ok(ApplyDecision::Rejected(format!(
            "finding `{}` is not listed in this revision's description",
            payload.finding_id
        )));
    };

    // A scope disposition is the resolution a finding asks for in its own
    // structured fields; it is not a way to dismiss a finding. Without that
    // request the worker must reject (and the owner gate applies) or fix it.
    // When the finding does ask, the evidence must cite the rationale it named.
    if !payload.disposition.is_rejection() {
        if matched.required_resolution != Some(boss_pr_review::ReviewFindingResolution::ScopeDisposition) {
            return Ok(ApplyDecision::Rejected(format!(
                "finding `{}` does not ask for a scope disposition, so `{}` cannot resolve it; fix it, or reject it \
                 with `rejected_premise`, `not_reproducible` or `already_handled` and checkable evidence",
                payload.finding_id,
                payload.disposition.as_str()
            )));
        }
        let rationale = matched.resolution_rationale.as_deref().unwrap_or("").trim();
        if rationale.is_empty() {
            return Ok(ApplyDecision::Rejected(format!(
                "finding `{}` asks for a scope disposition but lists no resolution rationale, so `{}` cannot resolve it",
                payload.finding_id,
                payload.disposition.as_str()
            )));
        }
        let missing = boss_pr_review::unmatched_resolution_citations(&payload.evidence, rationale);
        if !missing.is_empty() {
            return Ok(ApplyDecision::Rejected(format!(
                "finding `{}` asks for a scope disposition whose rationale is `{rationale}`; evidence must cite the \
                 PR, commit, or file:line that rationale names. Missing citations: {}. Unrelated checkable evidence does not resolve it — \
                 a real disagreement is `rejected_premise`, `not_reproducible` or `already_handled`",
                payload.finding_id,
                missing.join("; ")
            )));
        }
    }

    let root_id = chain_helpers::chain_root(tx, &task.id)?;
    let root_task = if root_id == task.id {
        None
    } else {
        query_task(tx, &root_id)?
    };
    let pr_url = root_task
        .as_ref()
        .and_then(|t| t.pr_url.clone())
        .or_else(|| task.pr_url.clone())
        .or_else(|| {
            tx.query_row(
                "SELECT b.pr_url
                 FROM pr_review_verdicts v
                 JOIN pr_review_batches b ON b.id = v.batch_id
                 WHERE v.revision_task_id = ?1
                 ORDER BY v.created_at DESC LIMIT 1",
                params![&task.id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
        });
    let review_round = root_task.as_ref().map(|t| t.review_cycle).unwrap_or(task.review_cycle);
    let finding_snapshot = super::finding_identity::snapshot(matched)?;
    let prior =
        super::finding_identity::prior_decision(tx, pr_url.as_deref(), &matched.id, &finding_snapshot, &task.id)?;
    if let Some(prior_id) = prior.as_deref() {
        let (answer, disposition): (Option<String>, String) = tx.query_row(
            "SELECT owner_answer, disposition FROM pr_review_finding_dispositions WHERE id = ?1",
            [prior_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if answer.as_deref() == Some(super::finding_confirmation::ANSWER_OVERTURNED) {
            return Ok(ApplyDecision::Rejected(format!(
                "the repo owner overturned the disposition of finding `{}` on this PR; fix it instead of asking again",
                payload.finding_id
            )));
        }
        if disposition != payload.disposition.as_str() {
            return Ok(ApplyDecision::Rejected(format!(
                "finding `{}` already has an owner decision or pending question for `{disposition}`; a different disposition `{}` cannot reuse that decision",
                payload.finding_id,
                payload.disposition.as_str()
            )));
        }
        tracing::info!(finding_id = %payload.finding_id, prior_id,
            "reusing the earlier finding disposition, evidence and owner decision");
    }

    let id = next_id("fdp");
    let now = now_string();
    let reviewer_sources_json = serde_json::to_string(&matched.sources)?;

    tx.execute(
        "INSERT INTO pr_review_finding_dispositions
             (id, proposal_id, work_item_id, pr_url, review_round, finding_id,
              severity, reviewer_sources_json, disposition, evidence,
              triggered_confirmation, owner_answer, owner_answered_at, created_at, updated_at, finding_snapshot)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, NULL, NULL, ?11, ?11, ?12)",
        params![
            id,
            proposal_id,
            &task.id,
            pr_url,
            review_round,
            &matched.id,
            matched.severity.as_str(),
            reviewer_sources_json,
            payload.disposition.as_str(),
            &payload.evidence,
            now,
            finding_snapshot,
        ],
    )?;

    if let Some(prior_id) = prior {
        tx.execute(
            "UPDATE pr_review_finding_dispositions
             SET (disposition, evidence, triggered_confirmation, confirmation_question_id, owner_answer, owner_answered_at) =
                 (SELECT disposition, evidence, triggered_confirmation, confirmation_question_id, owner_answer, owner_answered_at
                  FROM pr_review_finding_dispositions WHERE id = ?2)
             WHERE id = ?1",
            params![id, prior_id],
        )?;
    } else if payload.disposition.is_rejection() {
        super::finding_confirmation::evaluate_trigger(tx, &task.id, parsed_findings.len(), &matched.severity)?;
    } else {
        tx.execute(
            "UPDATE pr_review_finding_dispositions SET triggered_confirmation = 1 WHERE id = ?1",
            [&id],
        )?;
    }

    Ok(ApplyDecision::Applied(ApplyOutcome {
        applied_ref: Some(id),
        post_commit_audit_line: None,
        review_batch_quorum_outcome: None,
        pending_events: PendingEvents::new(),
    }))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// List all stored finding dispositions for a work item, oldest first.
    pub fn list_finding_dispositions_for_work_item(&self, work_item_id: &str) -> Result<Vec<FindingDispositionRecord>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_FINDING_DISPOSITION}
             WHERE work_item_id = ?1
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![work_item_id], map_finding_disposition)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// List all stored finding dispositions for a PR, optionally filtered to a
    /// single review round, oldest first.
    pub fn list_finding_dispositions_for_pr(
        &self,
        pr_url: &str,
        review_round: Option<i64>,
    ) -> Result<Vec<FindingDispositionRecord>> {
        let conn = self.connect()?;
        let sql = format!(
            "{SELECT_FINDING_DISPOSITION}
             WHERE pr_url = ?1
               AND (?2 IS NULL OR review_round = ?2)
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![pr_url, review_round], map_finding_disposition)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use boss_pr_review::{
        RegressionCheck, ReviewFinding, ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingResolution,
        ReviewFindingSeverity, ReviewOrigin, ReviewResult, render_revision_instructions,
    };
    use boss_protocol::{FindingDispositionProposalPayload, ProposalErrorCode, ProposalKind, ProposalState};

    pub(crate) fn fixture_with_revision(tag: &str) -> (WorkDb, String, String, String) {
        let review = ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "Two issues found.".into(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .id("f_1")
                    .sources(vec!["claude_reviewer".into(), "codex_reviewer".into()])
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::Correctness)
                    .file("src/lib.rs")
                    .location("fn check, ~L42")
                    .title("Missing null guard")
                    .detail("Add a guard before dereferencing.")
                    .confidence(ReviewFindingConfidence::High)
                    .build(),
                ReviewFinding::builder()
                    .id("f_2")
                    .sources(vec!["grok_reviewer".into()])
                    .severity(ReviewFindingSeverity::Medium)
                    .category(ReviewFindingCategory::Tests)
                    .file("src/lib.rs")
                    .title("Missing edge test")
                    .detail("Add a test for empty input.")
                    .confidence(ReviewFindingConfidence::Medium)
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        };
        fixture_for_review(tag, &review)
    }

    /// A revision worker mid-run on the findings of `review`.
    pub(crate) fn fixture_for_review(tag: &str, review: &ReviewResult) -> (WorkDb, String, String, String) {
        let dir = std::env::temp_dir().join(format!(
            "boss-finding-disposition-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = WorkDb::open(dir.join("state.db")).unwrap();

        let pr_url = "https://github.com/org/repo/pull/42";
        let now = now_string();
        let parent_id = next_id("task");
        let revision_id = next_id("task");
        let execution_id = next_id("exec");

        let description = render_revision_instructions(review, ReviewOrigin { pr_number: Some(42) });

        let product = db
            .create_product(boss_protocol::CreateProductInput {
                name: "Demo".into(),
                description: None,
                repo_remote_url: Some("https://github.com/org/repo".into()),
                worker_branch_prefix: None,
                design_repo: None,
                docs_repo: None,
                merge_mechanism: None,
            })
            .unwrap();
        let product_id = product.id;

        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, pr_url, review_cycle, created_at, updated_at)
                 VALUES (?1, ?2, 'chore', 'Parent chore', 'Parent work', 'in_review', ?3, 2, ?4, ?4)",
                params![&parent_id, &product_id, pr_url, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tasks (id, product_id, kind, name, description, status, parent_task_id, created_via, created_at, updated_at)
                 VALUES (?1, ?2, 'revision', 'PR #42 review: 2 finding(s)', ?3, 'active', ?4, 'pr_review:prp_verdict_1', ?5, ?5)",
                params![&revision_id, &product_id, &description, &parent_id, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at)
                 VALUES (?1, ?2, 'revision_implementation', 'running', 'https://github.com/org/repo', ?3, ?3)",
                params![&execution_id, &revision_id, &now],
            )
            .unwrap();
        }
        (db, revision_id, execution_id, pr_url.to_owned())
    }

    #[test]
    fn unknown_finding_id_is_refused_synchronously_without_storing_any_row() {
        let (db, revision_id, execution_id, _pr_url) = fixture_with_revision("unknown");
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "f_999".into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: "src/lib.rs:42 already guards null".into(),
        })
        .unwrap();

        let err = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: "key-unknown",
            })
            .unwrap()
            .expect_err("unknown finding id must be refused");

        assert_eq!(err.code, ProposalErrorCode::NotAccepted);
        assert!(
            err.message.contains("f_999"),
            "refusal should name the unknown finding id: {}",
            err.message
        );
        assert!(
            db.list_worker_proposals_for_work_item(&revision_id, None, None)
                .unwrap()
                .is_empty(),
            "synchronous refusal must not store a worker_proposals row"
        );
        assert!(
            db.list_finding_dispositions_for_work_item(&revision_id)
                .unwrap()
                .is_empty(),
            "synchronous refusal must not store a pr_review_finding_dispositions row"
        );
    }

    #[test]
    fn accepted_finding_disposition_stores_all_fields_and_is_queryable() {
        let (db, revision_id, execution_id, pr_url) = fixture_with_revision("accepted");
        let evidence = "src/lib.rs:42 already returns early on None; verified with `bazel test //src:lib_test`";
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "f_1".into(),
            disposition: FindingDisposition::RejectedPremise,
            evidence: evidence.into(),
        })
        .unwrap();

        let outcome = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: "key-f1",
            })
            .unwrap()
            .expect("known finding id must be accepted");

        assert!(!outcome.already_submitted);
        assert_eq!(outcome.proposal.kind, ProposalKind::FindingDisposition);
        assert_eq!(outcome.proposal.state, ProposalState::Applied);
        let applied_ref = outcome
            .proposal
            .applied_ref
            .as_deref()
            .expect("applied_ref should point at the disposition row");

        let by_work_item = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(by_work_item.len(), 1);
        let row = &by_work_item[0];
        assert_eq!(row.id, applied_ref);
        assert_eq!(row.proposal_id, outcome.proposal.id);
        assert_eq!(row.work_item_id, revision_id);
        assert_eq!(row.pr_url.as_deref(), Some(pr_url.as_str()));
        assert_eq!(row.review_round, 2);
        assert_eq!(row.finding_id, "f_1");
        assert_eq!(row.severity, "high");
        assert_eq!(row.reviewer_sources, vec!["claude_reviewer", "codex_reviewer"]);
        assert_eq!(row.disposition, FindingDisposition::RejectedPremise);
        assert_eq!(row.evidence, evidence);
        assert!(
            row.triggered_confirmation,
            "a high-severity rejection is one the repo owner has to confirm"
        );
        assert_eq!(row.owner_answer, None);
        assert_eq!(row.owner_answered_at, None);
        assert!(!row.created_at.is_empty());
        assert!(!row.updated_at.is_empty());

        let by_pr = db.list_finding_dispositions_for_pr(&pr_url, Some(2)).unwrap();
        assert_eq!(by_pr, by_work_item);
        assert!(
            db.list_finding_dispositions_for_pr(&pr_url, Some(1))
                .unwrap()
                .is_empty()
        );
    }

    fn high_deferred_scope_asking_for_disposition() -> ReviewResult {
        ReviewResult {
            pr_url: "https://github.com/org/repo/pull/42".into(),
            head_sha: "cafebabe".into(),
            summary: "One deferral.".into(),
            revision_warranted: true,
            findings: vec![
                ReviewFinding::builder()
                    .id("C1")
                    .sources(vec!["claude_reviewer".into()])
                    .severity(ReviewFindingSeverity::High)
                    .category(ReviewFindingCategory::DeferredScope)
                    .file("src/lib.rs")
                    .title("Case left without a hunk")
                    .detail("Record that the work was handled by an earlier PR.")
                    .confidence(ReviewFindingConfidence::High)
                    .required_resolution(ReviewFindingResolution::ScopeDisposition)
                    .resolution_rationale("The hunk already landed in mono#3780")
                    .build(),
            ],
            regression_check: RegressionCheck {
                performed: true,
                suspected_deletions: vec![],
            },
        }
    }

    #[test]
    fn high_scope_disposition_with_unrelated_checkable_evidence_is_refused() {
        let (db, revision_id, execution_id, _) =
            fixture_for_review("mismatch-rationale", &high_deferred_scope_asking_for_disposition());
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "C1".into(),
            disposition: FindingDisposition::ScopeDisposition,
            evidence: "src/lib.rs:42 already guards the empty case".into(),
        })
        .unwrap();

        let err = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: &execution_id,
                work_item_id: &revision_id,
                kind: ProposalKind::FindingDisposition,
                payload_json: &payload,
                idempotency_key: "key-mismatch",
            })
            .unwrap()
            .expect_err("unrelated checkable evidence must not resolve a requested rationale");

        assert_eq!(err.code, ProposalErrorCode::NotAccepted);
        assert!(
            err.message.contains("Missing citations: mono#3780"),
            "refusal must name the missing citation: {}",
            err.message
        );
        assert!(
            db.list_finding_dispositions_for_work_item(&revision_id)
                .unwrap()
                .is_empty(),
            "a mismatched scope disposition must not store a row"
        );
    }

    #[test]
    fn high_scope_disposition_is_accepted_when_evidence_cites_the_rationale() {
        let (db, revision_id, execution_id, _) =
            fixture_for_review("match-rationale", &high_deferred_scope_asking_for_disposition());
        let evidence = "`git log` shows mono#3780 landed the hunk at src/lib.rs:42";
        let payload = serde_json::to_string(&FindingDispositionProposalPayload {
            finding_id: "C1".into(),
            disposition: FindingDisposition::ScopeDisposition,
            evidence: evidence.into(),
        })
        .unwrap();

        db.submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: &execution_id,
            work_item_id: &revision_id,
            kind: ProposalKind::FindingDisposition,
            payload_json: &payload,
            idempotency_key: "key-match",
        })
        .unwrap()
        .expect("evidence that cites the rationale must be accepted");

        let rows = db.list_finding_dispositions_for_work_item(&revision_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].disposition, FindingDisposition::ScopeDisposition);
        assert_eq!(rows[0].evidence, evidence);
        assert!(rows[0].triggered_confirmation);
    }
}
