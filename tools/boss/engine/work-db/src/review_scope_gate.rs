//! Scope gate between a review verdict and revision filing.
//!
//! Ordinary findings still mint a revision. Findings the supervisor marked
//! `scope_expanding` are held on a child decision chore with a Needs Attention
//! card so a human can add them to a revision, drop them, or file follow-up
//! work. An unanswered card does not block the rest of the revision or the PR.

use super::*;
use boss_pr_review::{ConsolidatedFinding, DroppedScopeFinding, ReviewOrigin};
use boss_protocol::{
    CreateRevisionInput, ExecutionStatus, OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion,
    OperatorQuestionView, ReasoningMode,
};

/// `created_via` prefix for the child decision chore. Exact
/// `pr_review:<proposal_id>` lookups for ordinary remediations do not match.
pub const CREATED_VIA_PREFIX: &str = "pr_review:scope:";
/// Revision/follow-up minted when the human marks held findings in scope.
pub const CREATED_VIA_ACCEPTED_PREFIX: &str = "pr_review:scope-accepted:";
/// Follow-up minted when the human asks for separate work.
pub const CREATED_VIA_FOLLOWUP_PREFIX: &str = "pr_review:scope-followup:";

pub const CHOICE_IN_SCOPE: &str = "In scope: add to a revision";
pub const CHOICE_OUT_OF_SCOPE: &str = "Out of scope: drop";
pub const CHOICE_FOLLOW_UP: &str = "Separate work: propose a follow-up";

const FINDINGS_JSON_MARKER: &str = "FINDINGS_JSON:\n";
const QUESTION_TEXT: &str = "Review findings would expand this PR's scope. How should they be handled?";

#[derive(Debug, Clone)]
pub(crate) struct PartitionedFindings {
    pub ordinary: Vec<ConsolidatedFinding>,
    pub scoped: Vec<ConsolidatedFinding>,
}

pub(crate) fn created_via_for_decision(cycle_root_id: &str, proposal_id: &str) -> String {
    format!("{CREATED_VIA_PREFIX}{cycle_root_id}:{proposal_id}")
}

pub(crate) fn is_scope_gate_item(task: &Task) -> bool {
    task.created_via.starts_with(CREATED_VIA_PREFIX)
}

pub(crate) fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub(crate) fn titles_match(left: &str, right: &str) -> bool {
    normalize_title(left) == normalize_title(right)
}

pub(crate) fn partition_findings(findings: &[ConsolidatedFinding], dropped_titles: &[String]) -> PartitionedFindings {
    let mut ordinary = Vec::new();
    let mut scoped = Vec::new();
    for finding in findings {
        if dropped_titles.iter().any(|title| titles_match(title, &finding.title)) {
            continue;
        }
        if finding.scope_expanding {
            scoped.push(finding.clone());
        } else {
            ordinary.push(finding.clone());
        }
    }
    PartitionedFindings { ordinary, scoped }
}

fn parse_finding_line(line: &str) -> Option<(String, String, String)> {
    let (id, rest) = line.trim().split_once(" [")?;
    let (reason, title) = rest.split_once("] ")?;
    if id.is_empty() || title.trim().is_empty() {
        return None;
    }
    if !boss_pr_review::scope_reason_is_well_formed(reason) {
        return None;
    }
    Some((id.to_owned(), reason.to_owned(), title.trim().to_owned()))
}

fn finding_line(finding: &ConsolidatedFinding) -> String {
    let id = finding.id.as_deref().unwrap_or("finding");
    let reason = finding.scope_reason.as_deref().unwrap_or("A");
    format!("{id} [{reason}] {}", finding.title)
}

fn question_explanation(findings: &[ConsolidatedFinding]) -> String {
    let mut lines = vec![
        "These review findings would expand the PR's scope. They were left out of the revision. \
         Choose one action for all listed findings. An unanswered decision does not block the rest \
         of the revision or the PR."
            .to_owned(),
        String::new(),
    ];
    for finding in findings {
        lines.push(finding_line(finding));
    }
    lines.join("\n")
}

fn decision_chore_description(findings: &[ConsolidatedFinding]) -> Result<String> {
    let json = serde_json::to_string_pretty(findings)?;
    Ok(format!(
        "Review findings held for a human scope decision. An unanswered decision does not block \
         the rest of the revision or the PR.\n\n{FINDINGS_JSON_MARKER}{json}\n"
    ))
}

fn findings_from_decision_description(description: &str) -> Result<Vec<ConsolidatedFinding>> {
    let Some((_, json)) = description.split_once(FINDINGS_JSON_MARKER) else {
        anyhow::bail!("scope-gate chore is missing findings payload");
    };
    serde_json::from_str(json.trim()).context("scope-gate chore findings JSON")
}

fn parse_cycle_root_from_created_via(created_via: &str) -> Option<&str> {
    let rest = created_via.strip_prefix(CREATED_VIA_PREFIX)?;
    rest.rsplit_once(':').map(|(cycle_root_id, _)| cycle_root_id)
}

fn scope_answer_type() -> OperatorAnswerType {
    OperatorAnswerType::multiple_choice(vec![
        OperatorChoiceOption::resume(CHOICE_IN_SCOPE),
        OperatorChoiceOption::resume(CHOICE_OUT_OF_SCOPE),
        OperatorChoiceOption::resume(CHOICE_FOLLOW_UP),
    ])
}

fn live_task_for_created_via(conn: &Connection, created_via: &str) -> Result<Option<Task>> {
    let existing_id: Option<String> = conn
        .query_row(
            "SELECT id FROM tasks
             WHERE created_via = ?1 AND deleted_at IS NULL
             ORDER BY created_at ASC, id ASC LIMIT 1",
            params![created_via],
            |row| row.get(0),
        )
        .optional()?;
    match existing_id {
        Some(id) => query_task(conn, &id),
        None => Ok(None),
    }
}

fn insert_scope_question(
    conn: &Connection,
    work_item_id: &str,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
) -> Result<()> {
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', NULL, ?6, 'S8_operator_question')",
        params![
            next_id("oq"),
            work_item_id,
            execution_id,
            proposal_id,
            serde_json::to_string(question)?,
            now_string(),
        ],
    )?;
    Ok(())
}

fn park_decision_chore(conn: &Connection, item_id: &str, question: &str) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        "review_scope_gate",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
             blocked_attempt_id = NULL, autostart = 0,
             dispatch_failed_reason = NULL, dispatch_failed_error = NULL, dispatch_failed_at = NULL,
             last_status_actor = ?4, updated_at = ?3
         WHERE id = ?1 AND deleted_at IS NULL AND status NOT IN ('done', 'archived')",
        params![item_id, question, now_string(), boss_protocol::LAST_STATUS_ACTOR_ENGINE],
    )?;
    crate::dispatch_admission::resolve_deliberate_park_attention(conn, item_id)?;
    Ok(())
}

fn origin_not_revisable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RevisionGateError>().is_some_and(|gate| {
        matches!(
            gate,
            RevisionGateError::Merged { .. } | RevisionGateError::ClosedUnmerged { .. }
        )
    })
}

fn recorded_decision_block(question: &OperatorQuestionView, choice: &str, timestamp: &str) -> String {
    format!(
        "\n\n---\n\n## Review scope decision ({timestamp})\n\n\
- **Question:** {}\n\
- **Operator chose:** {choice}\n\
- **Findings:**\n{}\n\
An unanswered scope decision does not block the rest of the revision or the PR. \
This choice applies to the listed findings only.\n",
        question.text,
        question
            .explanation
            .lines()
            .filter_map(parse_finding_line)
            .map(|(id, reason, title)| format!("  - `{id}` [{reason}] {title}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub(crate) fn load_dropped_scope_findings(conn: &Connection, cycle_root_id: &str) -> Result<Vec<DroppedScopeFinding>> {
    let prefix = format!("{CREATED_VIA_PREFIX}{cycle_root_id}:%");
    let mut stmt = conn.prepare(
        "SELECT oq.question_json, oq.answer_json
         FROM tasks t
         JOIN operator_questions oq ON oq.work_item_id = t.id
         WHERE t.created_via LIKE ?1
           AND oq.status = 'answered'
         ORDER BY oq.created_at ASC, oq.id ASC",
    )?;
    let rows = stmt.query_map(params![prefix], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut dropped = Vec::new();
    for row in rows {
        let (question_json, answer_json) = row?;
        let Some(answer_json) = answer_json else {
            continue;
        };
        let question: OperatorQuestion = serde_json::from_str(&question_json)?;
        let answer: OperatorAnswer = serde_json::from_str(&answer_json)?;
        let OperatorAnswer::MultipleChoice { value } = answer else {
            continue;
        };
        if value != CHOICE_OUT_OF_SCOPE {
            continue;
        }
        for (id, reason, title) in question.explanation.lines().filter_map(parse_finding_line) {
            dropped.push(DroppedScopeFinding {
                id: Some(id),
                title,
                scope_reason: reason,
                decision: value.clone(),
            });
        }
    }
    Ok(dropped)
}

pub(crate) fn dropped_titles_for_cycle(conn: &Connection, cycle_root_id: &str) -> Result<Vec<String>> {
    Ok(load_dropped_scope_findings(conn, cycle_root_id)?
        .into_iter()
        .map(|finding| finding.title)
        .collect())
}

/// Shared transaction pieces for answering a scope-gate card. Bundled so the
/// answer and materialize helpers stay under clippy's argument cap.
pub(crate) struct ScopeGateTx<'a, 'tx> {
    pub pending: &'a mut PendingEvents,
    pub tx: &'a rusqlite::Transaction<'tx>,
    pub pr_checker: &'a dyn PrStateChecker,
    pub attribution: crate::task_status_audit::WriteAttribution<'a>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Findings the repo owner already marked out of scope on this PR.
    pub fn dropped_review_scope_findings(&self, cycle_root_id: &str) -> Result<Vec<DroppedScopeFinding>> {
        let conn = self.connect()?;
        load_dropped_scope_findings(&conn, cycle_root_id)
    }

    /// File one Needs Attention decision for this round's scope-expanding findings.
    /// Idempotent on `pr_review:scope:<cycle_root_id>:<proposal_id>`.
    pub(crate) fn raise_review_scope_gate_decision(
        &self,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
        pr_number: i64,
        findings: &[ConsolidatedFinding],
    ) -> Result<Task> {
        anyhow::ensure!(
            !findings.is_empty(),
            "scope-gate decision requires at least one finding"
        );
        let created_via = created_via_for_decision(cycle_root_id, proposal_id);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = live_task_for_created_via(&tx, &created_via)? {
            return Ok(existing);
        }
        let name = if findings.len() == 1 {
            format!("Review scope: {}", findings[0].title)
        } else {
            format!("Review scope: {} findings", findings.len())
        };
        let chore = insert_chore_with_project_in_tx(
            &tx,
            CreateChoreInput::builder()
                .product_id(origin.product_id.clone())
                .name(name)
                .description(decision_chore_description(findings)?)
                .created_via(created_via)
                .autostart(false)
                .force_duplicate(true)
                .maybe_origin_task_short_id(origin.short_id)
                .origin_pr_number(pr_number)
                .maybe_repo_remote_url(origin.repo_remote_url.clone())
                .build(),
            origin.project_id.as_deref(),
        )?;
        let now = now_string();
        let execution = insert_execution(
            &tx,
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Cancelled)
                .finished_at(now)
                .build(),
        )?;
        let question = OperatorQuestion {
            text: QUESTION_TEXT.to_owned(),
            answer_type: scope_answer_type(),
            explanation: question_explanation(findings),
        };
        insert_scope_question(&tx, &chore.id, &execution.id, proposal_id, &question)?;
        park_decision_chore(&tx, &chore.id, QUESTION_TEXT)?;
        let parked = query_task(&tx, &chore.id)?.context("missing scope-gate chore after park")?;
        tx.commit()?;
        Ok(parked)
    }

    pub(crate) fn answer_review_scope_gate_in_tx(
        &self,
        ctx: &mut ScopeGateTx<'_, '_>,
        task: &Task,
        question: &OperatorQuestionView,
        choice: &str,
        now: &str,
        answered_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        anyhow::ensure!(
            choice == CHOICE_IN_SCOPE || choice == CHOICE_OUT_OF_SCOPE || choice == CHOICE_FOLLOW_UP,
            "unknown review scope-gate choice `{choice}`"
        );
        let created_via = task.created_via.as_str();
        let cycle_root_id = parse_cycle_root_from_created_via(created_via)
            .ok_or_else(|| anyhow::anyhow!("scope-gate chore is missing cycle-root provenance"))?;
        let proposal_id = created_via
            .rsplit_once(':')
            .map(|(_, proposal_id)| proposal_id)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("scope-gate chore is missing proposal provenance"))?;
        let parent = query_task(ctx.tx, cycle_root_id)?
            .ok_or_else(|| anyhow::anyhow!("scope-gate cycle root {cycle_root_id} is missing"))?;
        let timestamp = answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
        let block = recorded_decision_block(question, choice, &timestamp);
        let description = format!("{}{block}", parent.description);
        crate::description_guard::validate_description_update(&parent.description, &description, false)?;
        ctx.tx.execute(
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1 AND deleted_at IS NULL",
            params![parent.id, description, now],
        )?;

        if choice != CHOICE_OUT_OF_SCOPE {
            let findings = findings_from_decision_description(&task.description)?;
            let mut ordinary = parent.clone();
            ordinary.description = description.clone();
            self.materialize_held_scope_findings(ctx, &ordinary, cycle_root_id, proposal_id, choice, &findings)?;
        }
        Ok(())
    }

    fn materialize_held_scope_findings(
        &self,
        ctx: &mut ScopeGateTx<'_, '_>,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
        choice: &str,
        findings: &[ConsolidatedFinding],
    ) -> Result<()> {
        let review_result = scope_findings_review_result(origin.pr_url.as_deref().unwrap_or(""), findings);
        let origin_meta = ReviewOrigin {
            pr_number: origin
                .pr_url
                .as_deref()
                .and_then(stored_pr_number)
                .or(origin.origin_pr_number),
        };
        let title = boss_pr_review::render_revision_title(origin_meta, findings.len());
        let instructions = boss_pr_review::render_revision_instructions(&review_result, origin_meta);
        let created_via = if choice == CHOICE_FOLLOW_UP {
            format!("{CREATED_VIA_FOLLOWUP_PREFIX}{proposal_id}")
        } else {
            format!("{CREATED_VIA_ACCEPTED_PREFIX}{proposal_id}")
        };
        if choice == CHOICE_FOLLOW_UP {
            let followup = insert_review_findings_followup(
                ctx.tx,
                ReviewFindingsFollowupInsert::builder()
                    .product_id(origin.product_id.clone())
                    .name(title)
                    .created_via(created_via)
                    .description(instructions)
                    .chain_root_id(cycle_root_id)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            )?;
            if task_accepts_execution(&followup) {
                reconcile_work_item_execution(
                    ctx.tx,
                    &mut ExecutionReconcileResult::default(),
                    &followup.id,
                    ExecutionKind::ChoreImplementation,
                    ExecutionStatus::Ready,
                )?;
            }
            return Ok(());
        }
        let input = CreateRevisionInput::builder()
            .parent_task_id(cycle_root_id)
            .description(instructions)
            .name(title)
            .created_via(created_via)
            .reasoning(ReasoningMode::Standard)
            .build();
        match assert_parent_revisable_and_insert_as_actor_with_provenance(
            ctx.pending,
            ctx.tx,
            input,
            ctx.pr_checker,
            ctx.attribution.actor,
            ctx.attribution.provenance,
        ) {
            Ok(_) => Ok(()),
            Err(error) if origin_not_revisable(&error) => {
                let followup = insert_review_findings_followup(
                    ctx.tx,
                    ReviewFindingsFollowupInsert::builder()
                        .product_id(origin.product_id.clone())
                        .name(boss_pr_review::render_post_merge_followup_title(
                            origin_meta,
                            findings.len(),
                        ))
                        .created_via(format!("{CREATED_VIA_FOLLOWUP_PREFIX}{proposal_id}"))
                        .description(instructions_for_closed_origin(
                            &origin.pr_url,
                            &review_result,
                            origin_meta,
                        ))
                        .chain_root_id(cycle_root_id)
                        .reasoning(ReasoningMode::Standard)
                        .build(),
                )?;
                if task_accepts_execution(&followup) {
                    reconcile_work_item_execution(
                        ctx.tx,
                        &mut ExecutionReconcileResult::default(),
                        &followup.id,
                        ExecutionKind::ChoreImplementation,
                        ExecutionStatus::Ready,
                    )?;
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

fn scope_findings_review_result(pr_url: &str, findings: &[ConsolidatedFinding]) -> boss_pr_review::ReviewResult {
    boss_pr_review::SupervisorVerdict {
        batch_id: "scope-gate".to_owned(),
        pr_url: pr_url.to_owned(),
        target_sha: String::new(),
        phase: boss_protocol::ReviewBatchPhase::PreMerge,
        summary: "Scope-expanding review findings the repo owner marked for work.".to_owned(),
        revision_warranted: true,
        findings: findings.to_vec(),
        contradictions: Vec::new(),
        rejected: Vec::new(),
    }
    .to_review_result()
}

fn instructions_for_closed_origin(
    pr_url: &Option<String>,
    review_result: &boss_pr_review::ReviewResult,
    origin: ReviewOrigin,
) -> String {
    let mut instructions = match pr_url.as_deref() {
        Some(url) => boss_pr_review::render_post_merge_followup_provenance(url),
        None => String::new(),
    };
    instructions.push_str(&boss_pr_review::render_revision_instructions(review_result, origin));
    instructions
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_pr_review::{ReviewFindingCategory, ReviewFindingConfidence, ReviewFindingSeverity};

    fn finding(id: &str, title: &str, expanding: bool, reason: Option<&str>) -> ConsolidatedFinding {
        ConsolidatedFinding::builder()
            .id(id)
            .severity(ReviewFindingSeverity::High)
            .category(ReviewFindingCategory::Correctness)
            .confidence(ReviewFindingConfidence::High)
            .file("src/lib.rs")
            .title(title)
            .detail("detail")
            .sources(vec!["claude-1".to_owned()])
            .scope_expanding(expanding)
            .maybe_scope_reason(reason.map(str::to_owned))
            .build()
    }

    #[test]
    fn mixed_findings_split_and_dropped_titles_are_omitted() {
        let findings = vec![
            finding("C1", "Unchecked index", false, None),
            finding("C2", "Stored bouts would duplicate", true, Some("A+C")),
            finding("C3", "Dropped already", true, Some("B")),
        ];
        let partitioned = partition_findings(&findings, &["dropped already".to_owned()]);
        assert_eq!(partitioned.ordinary.len(), 1);
        assert_eq!(partitioned.ordinary[0].id.as_deref(), Some("C1"));
        assert_eq!(partitioned.scoped.len(), 1);
        assert_eq!(partitioned.scoped[0].id.as_deref(), Some("C2"));
    }

    #[test]
    fn finding_lines_round_trip_id_reason_and_title() {
        let finding = finding(
            "C2",
            "Stored repechage bouts would duplicate on re-sync",
            true,
            Some("A+C"),
        );
        let line = finding_line(&finding);
        let parsed = parse_finding_line(&line).expect("parseable");
        assert_eq!(parsed.0, "C2");
        assert_eq!(parsed.1, "A+C");
        assert_eq!(parsed.2, "Stored repechage bouts would duplicate on re-sync");
    }

    #[test]
    fn created_via_encodes_cycle_root_and_proposal() {
        let value = created_via_for_decision("task_abc", "wp_1");
        assert_eq!(value, "pr_review:scope:task_abc:wp_1");
        assert_eq!(parse_cycle_root_from_created_via(&value), Some("task_abc"));
        assert!(value.starts_with(CREATED_VIA_PREFIX));
        assert!(!value.starts_with(CREATED_VIA_ACCEPTED_PREFIX));
    }
}
