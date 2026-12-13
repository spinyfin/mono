//! Scope gate between a review verdict and revision filing.
//!
//! Ordinary findings still mint a revision. Findings the supervisor marked
//! `scope_expanding` are held on a child decision chore with a Needs Attention
//! card so a human can choose per finding: add to a revision, drop, or file
//! follow-up work. An unanswered card does not block the rest of the revision
//! or the PR.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::*;
use boss_pr_review::{ConsolidatedFinding, DroppedScopeFinding, ReviewOrigin, parse_revision_findings};
use boss_protocol::{
    CreateRevisionInput, ExecutionStatus, OperatorAnswerType, OperatorChoiceItem, OperatorQuestion,
    OperatorQuestionSubject, OperatorQuestionView, ReasoningMode,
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

const ANSWER_UNANSWERED: &str = "unanswered";
const ANSWER_IN_SCOPE: &str = "in_scope";
const ANSWER_DROPPED: &str = "dropped";
const ANSWER_FOLLOW_UP: &str = "follow_up";

const FINDINGS_JSON_MARKER: &str = "FINDINGS_JSON:\n";
/// Longest PR title (or fallback work-item name) carried into a decision card
/// title, so a long title cannot crowd out the "Scope decision for PR #n" lead.
const TITLE_NAME_MAX_CHARS: usize = 72;

const MIGRATE_REVIEW_SCOPE_DECISIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS pr_review_scope_decisions (
    id TEXT PRIMARY KEY,
    product_id TEXT NOT NULL,
    work_item_id TEXT NOT NULL,
    decision_task_id TEXT NOT NULL,
    proposal_id TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    review_round INTEGER NOT NULL,
    finding_id TEXT NOT NULL,
    finding_file TEXT NOT NULL,
    finding_title TEXT NOT NULL,
    finding_key TEXT NOT NULL,
    severity TEXT NOT NULL,
    scope_reason TEXT NOT NULL,
    trigger_a INTEGER NOT NULL DEFAULT 0,
    trigger_b INTEGER NOT NULL DEFAULT 0,
    trigger_c INTEGER NOT NULL DEFAULT 0,
    trigger_d INTEGER NOT NULL DEFAULT 0,
    answer TEXT NOT NULL DEFAULT 'unanswered',
    raised_at INTEGER NOT NULL,
    answered_at INTEGER,
    UNIQUE(proposal_id, finding_id)
);
CREATE INDEX IF NOT EXISTS idx_pr_review_scope_decisions_cycle
    ON pr_review_scope_decisions (work_item_id, answer);
CREATE INDEX IF NOT EXISTS idx_pr_review_scope_decisions_stats
    ON pr_review_scope_decisions (product_id, raised_at);
";

pub(crate) fn migrate_review_scope_decisions(conn: &Connection) -> Result<()> {
    conn.execute_batch(MIGRATE_REVIEW_SCOPE_DECISIONS_SQL)?;
    Ok(())
}

pub(crate) const PR_LINKS_MIGRATION_ID: &str = "20261201_0600_review_scope_decision_pr_links";

/// Adds the PR link and title to each persisted decision row. They are plain
/// reference columns: nothing binds the decision chore to the PR lifecycle.
pub(crate) fn migrate_review_scope_decision_pr_links(conn: &Connection) -> Result<()> {
    for column in ["pr_url", "pr_title"] {
        let present: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('pr_review_scope_decisions') WHERE name = ?1",
            params![column],
            |row| row.get(0),
        )?;
        if present == 0 {
            conn.execute_batch(&format!(
                "ALTER TABLE pr_review_scope_decisions ADD COLUMN {column} TEXT"
            ))?;
        }
    }
    Ok(())
}

/// Remove legacy display-only bindings; the question subject retains the link.
pub(crate) fn migrate_scope_chore_bindings(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET pr_url = NULL WHERE created_via LIKE 'pr_review:scope:%'",
        [],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct PartitionedFindings {
    pub ordinary: Vec<ConsolidatedFinding>,
    pub scoped: Vec<ConsolidatedFinding>,
}

pub use boss_protocol::{
    ReviewScopeAnswerCounts, ReviewScopeProductStats, ReviewScopeStatsBucket, ReviewScopeStatsFilter,
    ReviewScopeStatsReport, ReviewScopeTriggerCounts,
};

pub(crate) fn created_via_for_decision(cycle_root_id: &str, proposal_id: &str) -> String {
    format!("{CREATED_VIA_PREFIX}{cycle_root_id}:{proposal_id}")
}

pub(crate) fn is_scope_gate_item(task: &Task) -> bool {
    task.created_via.starts_with(CREATED_VIA_PREFIX)
}

/// SQL predicate: this row's `pr_url` is a PR-lifecycle binding.
///
/// Scope-gate and merge-intent decision chores reference their PR through
/// provenance / question context, never a lifecycle binding. Keep this guard
/// for legacy or malformed rows.
pub(crate) fn binds_pr_lifecycle_sql(qualified_created_via: &str) -> String {
    format!(
        "({qualified_created_via} NOT LIKE '{CREATED_VIA_PREFIX}%' AND {qualified_created_via} NOT LIKE '{}%')",
        crate::merge_intent_decision::CREATED_VIA_PREFIX
    )
}

pub(crate) fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub(crate) fn normalize_file(file: &str) -> String {
    file.trim().trim_start_matches("./").to_ascii_lowercase()
}

/// Stable suppression key combining normalized file path and normalized title.
pub(crate) fn finding_identity_key(file: &str, title: &str) -> String {
    format!("{}\0{}", normalize_file(file), normalize_title(title))
}

/// Partition consolidated findings into ordinary must-fix items and held
/// scope-expanding items.
///
/// Ordinary (`scope_expanding == false`) findings are NEVER suppressed by prior
/// scope decisions. Only `scope_expanding == true` findings whose stable
/// `(file, title)` identity is pending, dropped, or routed to separate work are omitted.
pub(crate) fn partition_findings(
    findings: &[ConsolidatedFinding],
    suppressed_keys: &HashSet<String>,
) -> PartitionedFindings {
    let mut ordinary = Vec::new();
    let mut scoped = Vec::new();
    for finding in findings {
        if !finding.scope_expanding {
            ordinary.push(finding.clone());
            continue;
        }
        if suppressed_keys.contains(&finding_identity_key(&finding.file, &finding.title)) {
            continue;
        }
        scoped.push(finding.clone());
    }
    PartitionedFindings { ordinary, scoped }
}

/// A standing (non-overturned) rejection on this review cycle, keyed by
/// normalized `(file, title)` so a later round can recognise a re-raise.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct StandingRejection {
    pub finding_id: String,
    pub title: String,
    pub file: String,
    pub evidence: String,
    pub disposition: String,
    pub severity: String,
    pub owner_answer: Option<String>,
    /// The rationale the finding required, when it asked for a scope disposition.
    pub resolution_rationale: Option<String>,
}

impl StandingRejection {
    fn key(&self) -> String {
        finding_identity_key(&self.file, &self.title)
    }
}

/// A consolidated finding whose identity matches a standing rejection.
#[derive(Debug, Clone)]
pub(crate) struct HeldBackRejection {
    pub prior: StandingRejection,
    /// The re-raise's own finding id, when the supervisor set one.
    pub finding_id: Option<String>,
    /// True when the finding's detail states new evidence, so it stays in
    /// the revision instead of being held back.
    pub included_with_new_evidence: bool,
    /// True when the engine dropped this re-raise from the revision.
    pub silenced: bool,
}

/// A re-raise states new evidence only when it has a labelled `New evidence:`
/// line whose body is not a negation. Substring matches such as "no new
/// evidence" or a `file:line` without that label do not count.
pub(crate) fn detail_states_new_evidence(detail: &str) -> bool {
    let mut waiting_for_body = false;
    for raw in detail.lines() {
        let line = raw.replace("**", "").replace("__", "");
        let line = line.trim();
        if waiting_for_body {
            if line.is_empty() {
                continue;
            }
            return evidence_body_is_positive(line);
        }
        let normalized = line.to_ascii_lowercase();
        let Some(start) = normalized.find("new evidence:") else {
            continue;
        };
        let prefix = normalized[..start].trim_end();
        if prefix.split_whitespace().next_back() == Some("no") {
            return false;
        }
        if prefix.ends_with(|c: char| c.is_alphanumeric()) && !normalized[..start].ends_with(char::is_whitespace) {
            continue;
        }
        let rest = line[start + "new evidence:".len()..].trim();
        if rest.is_empty() {
            waiting_for_body = true;
            continue;
        }
        return evidence_body_is_positive(rest);
    }
    false
}

fn evidence_body_is_positive(body: &str) -> bool {
    let body = body.trim().trim_end_matches(['.', ';', '!']).to_ascii_lowercase();
    !body.is_empty() && !matches!(body.as_str(), "none" | "n/a" | "no new evidence")
}

fn may_silence_standing_rejection(prior: &StandingRejection, finding: &ConsolidatedFinding) -> bool {
    // A recorded scope disposition is the resolution the finding asked for,
    // not a contestable rejection, so a re-raise without new evidence is
    // always held back, whatever the severity.
    if prior.disposition == boss_protocol::SCOPE_DISPOSITION {
        return true;
    }
    let high_prior = matches!(prior.severity.as_str(), "critical" | "high");
    let high_reraise = matches!(
        finding.severity,
        boss_pr_review::ReviewFindingSeverity::Critical | boss_pr_review::ReviewFindingSeverity::High
    );
    !(high_prior || high_reraise) || prior.owner_answer.as_deref() == Some(ANSWER_CONFIRMED)
}

/// Standing (non-overturned) rejections on `cycle_root_id` and its revision
/// chain, keyed for identity-match against a later verdict.
pub(crate) fn standing_rejections_for_cycle(conn: &Connection, cycle_root_id: &str) -> Result<Vec<StandingRejection>> {
    let mut ids = chain_helpers::collect_chain_revision_ids(conn, cycle_root_id)?;
    ids.push(cycle_root_id.to_owned());
    let ids_json = id_array(&ids);

    let mut desc_stmt = conn.prepare(
        "SELECT id, description FROM tasks WHERE id IN (SELECT value FROM json_each(?1)) AND deleted_at IS NULL",
    )?;
    let mut parsed_by_task: HashMap<String, Vec<boss_pr_review::ParsedRevisionFinding>> = HashMap::new();
    let descriptions = desc_stmt.query_map([&ids_json], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in descriptions {
        let (task_id, description) = row?;
        parsed_by_task.insert(task_id, parse_revision_findings(&description));
    }

    let mut stmt = conn.prepare(
        "SELECT work_item_id, finding_id, disposition, evidence, severity, owner_answer
         FROM pr_review_finding_dispositions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
         ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map(params![ids_json], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut latest = HashMap::new();
    for row in rows {
        let (work_item_id, finding_id, disposition, evidence, severity, owner_answer) = row?;
        let Some(finding) = parsed_by_task
            .get(&work_item_id)
            .and_then(|parsed| parsed.iter().find(|finding| finding.id == finding_id))
        else {
            continue;
        };
        let rejection = StandingRejection {
            finding_id,
            title: finding.title.clone(),
            file: finding.file.clone(),
            evidence,
            disposition,
            severity,
            owner_answer,
            resolution_rationale: finding.resolution_rationale.clone(),
        };
        latest.insert(rejection.key(), rejection);
    }
    Ok(latest
        .into_values()
        .filter(|row| row.owner_answer.as_deref() != Some(ANSWER_OVERTURNED))
        .collect())
}

/// Hold back ordinary findings whose `(file, title)` identity matches a
/// standing rejection, unless the finding's detail states new evidence or
/// the prior rejection is a critical/high finding the owner has not
/// confirmed.
pub(crate) fn hold_back_standing_rejections(
    findings: &[ConsolidatedFinding],
    standing: &[StandingRejection],
) -> (Vec<ConsolidatedFinding>, Vec<HeldBackRejection>) {
    let by_key: HashMap<String, &StandingRejection> = standing.iter().map(|row| (row.key(), row)).collect();
    let mut ordinary = Vec::new();
    let mut held = Vec::new();
    for finding in findings {
        let key = finding_identity_key(&finding.file, &finding.title);
        match by_key.get(&key) {
            Some(prior) if detail_states_new_evidence(&finding.detail) => {
                ordinary.push(finding.clone());
                held.push(HeldBackRejection {
                    prior: (*prior).clone(),
                    finding_id: finding.id.clone(),
                    included_with_new_evidence: true,
                    silenced: false,
                });
            }
            Some(prior) if may_silence_standing_rejection(prior, finding) => {
                held.push(HeldBackRejection {
                    prior: (*prior).clone(),
                    finding_id: finding.id.clone(),
                    included_with_new_evidence: false,
                    silenced: true,
                });
            }
            Some(prior) => {
                ordinary.push(finding.clone());
                held.push(HeldBackRejection {
                    prior: (*prior).clone(),
                    finding_id: finding.id.clone(),
                    included_with_new_evidence: false,
                    silenced: false,
                });
            }
            None => ordinary.push(finding.clone()),
        }
    }
    (ordinary, held)
}

impl HeldBackRejection {
    pub(crate) fn recorded_id(&self) -> &str {
        self.finding_id.as_deref().unwrap_or(self.prior.finding_id.as_str())
    }
}

fn held_all_scope_dispositions(held: &[HeldBackRejection]) -> bool {
    !held.is_empty()
        && held
            .iter()
            .all(|row| row.prior.disposition == boss_protocol::SCOPE_DISPOSITION)
}

fn held_any_scope_disposition(held: &[HeldBackRejection]) -> bool {
    held.iter()
        .any(|row| row.prior.disposition == boss_protocol::SCOPE_DISPOSITION)
}

fn held_status(row: &HeldBackRejection) -> &'static str {
    if row.included_with_new_evidence {
        "re-filed with new evidence"
    } else if row.silenced {
        "held back (no new evidence)"
    } else if row.prior.disposition == boss_protocol::SCOPE_DISPOSITION {
        "resolved by a recorded scope disposition"
    } else {
        "re-filed; prior rejection is not owner-confirmed"
    }
}

fn stored_evidence_line(row: &HeldBackRejection) -> String {
    let rationale = row
        .prior
        .resolution_rationale
        .as_deref()
        .map(|r| format!(" Required rationale: {}.", r.trim().replace('\n', " ")))
        .unwrap_or_default();
    format!(
        "{rationale} Stored evidence: {evidence}",
        evidence = row.prior.evidence.trim().replace('\n', " ")
    )
}

/// Section appended to a revision description so the worker can cite the
/// existing disposition record for a re-raised finding.
pub(crate) fn render_previously_rejected_section(held: &[HeldBackRejection]) -> String {
    if held.is_empty() {
        return String::new();
    }
    let (heading, intro) = if held_all_scope_dispositions(held) {
        (
            "Previously resolved findings",
            "An earlier revision worker already recorded a matching scope disposition for these. \
             The engine is holding back a re-raise that does not state new evidence \
             on a labelled `New evidence:` line; a re-raise that does is listed above \
             and also here so you can cite the existing record.",
        )
    } else if held_any_scope_disposition(held) {
        (
            "Previously disposed findings",
            "An earlier revision worker already recorded a disposition for these. \
             The engine is holding back a re-raise that does not state new evidence \
             on a labelled `New evidence:` line; a re-raise that does, or a \
             critical/high finding whose rejection the owner has not confirmed, \
             is listed above and also here so you can cite the existing record.",
        )
    } else {
        (
            "Previously rejected findings",
            "An earlier revision worker already rejected these with evidence. \
             The engine is holding back a re-raise that does not state new evidence \
             on a labelled `New evidence:` line; a re-raise that does, or a \
             critical/high finding whose rejection the owner has not confirmed, \
             is listed above and also here so you can cite the existing record.",
        )
    };
    let mut out = format!("\n---\n\n## {heading}\n\n{intro}\n\n");
    for row in held {
        out.push_str(&format!(
            "- `{id}` [{file}] {title} — previously `{disposition}` ({status}).{evidence}\n",
            id = row.prior.finding_id,
            file = row.prior.file,
            title = row.prior.title,
            disposition = row.prior.disposition,
            status = held_status(row),
            evidence = stored_evidence_line(row),
        ));
    }
    out.push('\n');
    out
}

/// Attention body when every re-raise was silenced and no revision is minted.
pub(crate) fn render_held_back_attention_body(held: &[HeldBackRejection]) -> String {
    let ids: Vec<&str> = held.iter().map(HeldBackRejection::recorded_id).collect();
    let lead = if held_all_scope_dispositions(held) {
        "The latest review re-raised findings already resolved by a recorded scope disposition without a labelled \
         `New evidence:` line, so the engine did not mint another revision."
    } else if held_any_scope_disposition(held) {
        "The latest review re-raised previously disposed findings without a labelled \
         `New evidence:` line, so the engine did not mint another revision."
    } else {
        "The latest review re-raised previously rejected findings without a labelled \
         `New evidence:` line, so the engine did not mint another revision."
    };
    let mut out = format!(
        "{lead}\n\nHeld-back finding ids: {}\n\n",
        ids.iter().map(|id| format!("`{id}`")).collect::<Vec<_>>().join(", ")
    );
    for row in held {
        out.push_str(&format!(
            "- `{id}` [{file}] {title} — previously `{disposition}`.{evidence}\n",
            id = row.recorded_id(),
            file = row.prior.file,
            title = row.prior.title,
            disposition = row.prior.disposition,
            evidence = stored_evidence_line(row),
        ));
    }
    out
}

fn canonical_finding_ids(findings: &[ConsolidatedFinding]) -> Vec<String> {
    let mut used = HashSet::new();
    findings
        .iter()
        .enumerate()
        .map(|(index, finding)| {
            let base = finding
                .id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty() && !id.contains(['\n', '\r']))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("F{}", index + 1));
            if used.insert(base.clone()) {
                base
            } else {
                let mut suffix = 2usize;
                loop {
                    let candidate = format!("{base}-{suffix}");
                    if used.insert(candidate.clone()) {
                        break candidate;
                    }
                    suffix += 1;
                }
            }
        })
        .collect()
}

/// Card title: names the PR by number and title, never the finding (which the
/// item underneath already says). The caller passes the PR title, or the
/// owning work item's name when no PR title is known.
fn decision_title(pr_number: i64, pr_title: &str) -> String {
    let name = pr_title.trim();
    let shown: String = if name.chars().count() > TITLE_NAME_MAX_CHARS {
        let mut cut: String = name.chars().take(TITLE_NAME_MAX_CHARS).collect();
        cut.truncate(cut.trim_end().len());
        format!("{cut}…")
    } else {
        name.to_owned()
    };
    if shown.is_empty() {
        format!("Scope decision for PR #{pr_number}")
    } else {
        format!("Scope decision for PR #{pr_number}: {shown}")
    }
}

fn question_text(pr_number: i64, finding_count: usize) -> String {
    if finding_count == 1 {
        format!("A review finding goes beyond what PR #{pr_number} set out to do. What should happen to it?")
    } else {
        format!(
            "{finding_count} review findings go beyond what PR #{pr_number} set out to do. What should happen to each?"
        )
    }
}

fn question_explanation(finding_count: usize) -> String {
    let (lead, each) = if finding_count == 1 {
        ("This finding was left out of the automatic revision.", "Add it")
    } else {
        (
            "These findings were left out of the automatic revision.",
            "For each one, add it",
        )
    };
    format!(
        "{lead} {each} to a revision of this PR, drop it, or propose it as separate work. Leaving this \
         unanswered does not block the rest of the revision or the PR."
    )
}

/// Title of the PR as last recorded at the start of a run on the review
/// target or the cycle root, if any run captured one.
pub(crate) fn recorded_pr_title(conn: &Connection, work_item_ids: &[&str]) -> Result<Option<String>> {
    for id in work_item_ids {
        let title: Option<String> = conn
            .query_row(
                "SELECT pr_title_before FROM work_executions
                 WHERE work_item_id = ?1 AND pr_title_before IS NOT NULL AND TRIM(pr_title_before) <> ''
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(title) = title {
            return Ok(Some(title));
        }
    }
    Ok(None)
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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

fn scope_answer_type(
    findings: &[ConsolidatedFinding],
    ids: &[String],
    subject: OperatorQuestionSubject,
) -> OperatorAnswerType {
    let items = ids
        .iter()
        .zip(findings)
        .map(|(id, finding)| {
            OperatorChoiceItem::builder()
                .id(id.clone())
                .label(finding.title.trim().to_owned())
                .maybe_file(non_empty(&finding.file))
                .maybe_detail(non_empty(&finding.detail))
                .build()
        })
        .collect();
    OperatorAnswerType::PerItemChoice {
        items,
        choices: vec![
            CHOICE_IN_SCOPE.to_owned(),
            CHOICE_OUT_OF_SCOPE.to_owned(),
            CHOICE_FOLLOW_UP.to_owned(),
        ],
        bulk_labels: Vec::new(),
        subject: Some(subject),
    }
}

fn trigger_flags(scope_reason: &str) -> (i64, i64, i64, i64) {
    let mut a = 0;
    let mut b = 0;
    let mut c = 0;
    let mut d = 0;
    for part in scope_reason.split('+') {
        match part.trim() {
            "A" => a = 1,
            "B" => b = 1,
            "C" => c = 1,
            "D" => d = 1,
            _ => {}
        }
    }
    (a, b, c, d)
}

fn answer_code_for_choice(choice: &str) -> Result<&'static str> {
    match choice {
        CHOICE_IN_SCOPE => Ok(ANSWER_IN_SCOPE),
        CHOICE_OUT_OF_SCOPE => Ok(ANSWER_DROPPED),
        CHOICE_FOLLOW_UP => Ok(ANSWER_FOLLOW_UP),
        other => anyhow::bail!("unknown review scope-gate choice `{other}`"),
    }
}

fn decision_label_for_answer(answer: &str) -> &'static str {
    match answer {
        ANSWER_DROPPED => CHOICE_OUT_OF_SCOPE,
        ANSWER_FOLLOW_UP => CHOICE_FOLLOW_UP,
        ANSWER_IN_SCOPE => "In scope: revision pending",
        _ => "Awaiting decision",
    }
}

pub(crate) fn live_task_name_for_created_via(conn: &Connection, created_via: &str) -> Result<Option<String>> {
    Ok(live_task_for_created_via(conn, created_via)?.map(|task| task.name))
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
) -> Result<Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>> {
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    let now = now_string();
    let preserved =
        crate::gatekeeper::clear_pending_gatekeeper_for_item_in_tx(conn, work_item_id, Some(execution_id), &now)?;
    let question_id = next_id("oq");
    let question_json = serde_json::to_string(question)?;
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, original_question_json, status, withdrawn_reason, created_at, stuck_classification)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'open', NULL, ?6, 'S8_operator_question')",
        params![
            question_id,
            work_item_id,
            execution_id,
            proposal_id,
            question_json,
            now,
        ],
    )?;
    crate::finding_decision::enqueue(conn, &question_id, question)?;
    Ok(preserved)
}

fn park_decision_chore(conn: &Connection, item_id: &str, question: &str) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        "review_scope_gate",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', blocked_detail = ?2,
             blocked_attempt_id = NULL, autostart = 0, pr_url = NULL,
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

fn recorded_decision_block(
    question: &OperatorQuestionView,
    findings: &[ConsolidatedFinding],
    ids: &[String],
    choices: &BTreeMap<String, String>,
    timestamp: &str,
) -> String {
    let lines = ids
        .iter()
        .zip(findings)
        .map(|(id, finding)| {
            let reason = finding.scope_reason.as_deref().unwrap_or("A");
            let choice = choices.get(id).map(String::as_str).unwrap_or(CHOICE_OUT_OF_SCOPE);
            let file_suffix = if finding.file.trim().is_empty() {
                String::new()
            } else {
                format!(" (`{}`)", finding.file.trim())
            };
            format!("  - `{id}` [{reason}]{file_suffix} {} — **{choice}**", finding.title)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "\n\n---\n\n## Review scope decision ({timestamp})\n\n\
- **Question:** {}\n\
- **Decisions:**\n{lines}\n\
An unanswered scope decision does not block the rest of the revision or the PR. \
These choices apply to the listed findings only.\n",
        question.text,
    )
}

/// Stable `(file, title)` keys pending, dropped, or routed to separate work
/// for this review cycle, optionally excluding one proposal's own rows so a
/// retried apply does not suppress its own just-raised findings.
pub(crate) fn suppressed_keys_for_cycle(
    conn: &Connection,
    cycle_root_id: &str,
    exclude_proposal_id: Option<&str>,
) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT finding_key
         FROM pr_review_scope_decisions
         WHERE work_item_id = ?1
           AND answer IN ('dropped', 'follow_up', 'unanswered')
           AND (?2 IS NULL OR proposal_id != ?2)",
    )?;
    let rows = stmt.query_map(params![cycle_root_id, exclude_proposal_id], |row| {
        row.get::<_, String>(0)
    })?;
    let mut keys = HashSet::new();
    for row in rows {
        keys.insert(row?);
    }
    Ok(keys)
}

/// A scope decision and the proposal whose findings it applies to.
#[derive(Debug, Clone)]
pub(crate) struct RecordedScopeAnswer {
    pub answer: String,
    pub proposal_id: String,
}

/// Latest recorded scope-gate answer per finding identity for this cycle,
/// including the originating proposal's own rows. Guide generation reads this
/// so exclusion copy names the actual disposition instead of
/// [`suppressed_keys_for_cycle`], which skips the current proposal for
/// verdict-application retry semantics.
pub(crate) fn recorded_scope_answers_for_cycle(
    conn: &Connection,
    cycle_root_id: &str,
) -> Result<HashMap<String, RecordedScopeAnswer>> {
    let mut stmt = conn.prepare(
        "SELECT finding_key, answer, proposal_id
         FROM pr_review_scope_decisions
         WHERE work_item_id = ?1
         ORDER BY COALESCE(answered_at, 0) DESC, raised_at DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![cycle_root_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut answers = HashMap::new();
    for row in rows {
        let (key, answer, proposal_id) = row?;
        answers
            .entry(key)
            .or_insert(RecordedScopeAnswer { answer, proposal_id });
    }
    Ok(answers)
}

/// Prior scope-gate decisions to inject into later review briefs for this PR:
/// - every finding awaiting a decision (`unanswered`),
/// - every finding marked out of scope (`dropped`),
/// - every finding routed to separate work (`follow_up`), and
/// - every finding marked `in_scope` whose accepted revision/follow-up is still
///   open (non-terminal).
pub(crate) fn load_prior_scope_decisions(conn: &Connection, cycle_root_id: &str) -> Result<Vec<DroppedScopeFinding>> {
    let mut stmt = conn.prepare(
        "SELECT d.finding_id, d.finding_file, d.finding_title, d.scope_reason, d.answer
         FROM pr_review_scope_decisions d
         WHERE d.work_item_id = ?1
           AND (
               d.answer IN ('dropped', 'follow_up', 'unanswered')
               OR (
                   d.answer = 'in_scope'
                   AND EXISTS (
                       SELECT 1 FROM tasks t
                       WHERE t.created_via = ('pr_review:scope-accepted:' || d.proposal_id)
                         AND t.deleted_at IS NULL
                         AND t.status NOT IN ('done', 'archived')
                   )
               )
           )
         ORDER BY d.raised_at ASC, d.id ASC",
    )?;
    let rows = stmt.query_map(params![cycle_root_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut decisions = Vec::new();
    for row in rows {
        let (finding_id, finding_file, finding_title, scope_reason, answer) = row?;
        decisions.push(DroppedScopeFinding {
            id: Some(finding_id),
            file: (!finding_file.trim().is_empty()).then_some(finding_file),
            title: finding_title,
            scope_reason,
            decision: decision_label_for_answer(&answer).to_owned(),
        });
    }
    Ok(decisions)
}

fn record_answer(counts: &mut ReviewScopeAnswerCounts, answer: &str) {
    match answer {
        ANSWER_IN_SCOPE => counts.in_scope += 1,
        ANSWER_DROPPED => counts.dropped += 1,
        ANSWER_FOLLOW_UP => counts.follow_up += 1,
        _ => counts.unanswered += 1,
    }
}

struct StatsRow {
    decision_task_id: String,
    triggers: [i64; 4],
    answer: String,
    raised_at: i64,
    answered_at: Option<i64>,
}

#[derive(Default)]
struct BucketAccumulator {
    decision_tasks: BTreeSet<String>,
    bucket: ReviewScopeStatsBucket,
    answer_latencies_secs: Vec<i64>,
}

impl BucketAccumulator {
    fn record(&mut self, row: &StatsRow) {
        self.decision_tasks.insert(row.decision_task_id.clone());
        self.bucket.findings_held += 1;
        if row.triggers[0] != 0 {
            self.bucket.by_trigger.a += 1;
        }
        if row.triggers[1] != 0 {
            self.bucket.by_trigger.b += 1;
        }
        if row.triggers[2] != 0 {
            self.bucket.by_trigger.c += 1;
        }
        if row.triggers[3] != 0 {
            self.bucket.by_trigger.d += 1;
        }
        record_answer(&mut self.bucket.by_answer, &row.answer);
        for (trigger, flag) in ["a", "b", "c", "d"].into_iter().zip(row.triggers) {
            let counts = self.bucket.by_trigger_answer.entry(trigger.to_owned()).or_default();
            if flag != 0 {
                record_answer(counts, &row.answer);
            }
        }
        if row.answer != ANSWER_UNANSWERED
            && let Some(answered_at) = row.answered_at
        {
            self.answer_latencies_secs
                .push(answered_at.saturating_sub(row.raised_at).max(0));
        }
    }

    fn finish(mut self) -> ReviewScopeStatsBucket {
        self.bucket.decisions_raised = self.decision_tasks.len() as u64;
        self.bucket.median_time_to_answer_secs = compute_median(&mut self.answer_latencies_secs);
        let rate =
            |count: u64| (self.bucket.findings_held > 0).then(|| count as f64 / self.bucket.findings_held as f64);
        let t = &self.bucket.by_trigger;
        self.bucket.trigger_rates = [("a", t.a), ("b", t.b), ("c", t.c), ("d", t.d)]
            .into_iter()
            .map(|(key, count)| (key.to_owned(), rate(count)))
            .collect();
        let a = &self.bucket.by_answer;
        self.bucket.answer_rates = [
            ("in_scope", a.in_scope),
            ("dropped", a.dropped),
            ("follow_up", a.follow_up),
            ("unanswered", a.unanswered),
        ]
        .into_iter()
        .map(|(key, count)| (key.to_owned(), rate(count)))
        .collect();
        self.bucket
    }
}

pub(crate) fn compute_median(values: &mut [i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2)
    }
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
    /// Prior scope decisions on this PR (dropped, follow-up, and pending
    /// in-scope) for later-round brief context.
    pub fn dropped_review_scope_findings(&self, cycle_root_id: &str) -> Result<Vec<DroppedScopeFinding>> {
        let conn = self.connect()?;
        load_prior_scope_decisions(&conn, cycle_root_id)
    }

    /// Aggregate query over durable `pr_review_scope_decisions` rows, grouped
    /// by product with overall totals.
    pub fn review_scope_stats(&self, filter: &ReviewScopeStatsFilter) -> Result<ReviewScopeStatsReport> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT d.product_id, COALESCE(p.name, d.product_id), COALESCE(p.slug, d.product_id),
                    d.decision_task_id, d.trigger_a, d.trigger_b, d.trigger_c, d.trigger_d,
                    d.answer, d.raised_at, d.answered_at
             FROM pr_review_scope_decisions d
             LEFT JOIN products p ON p.id = d.product_id
             WHERE (?1 IS NULL OR d.product_id = ?1 OR p.slug = ?1)
               AND (?2 IS NULL OR d.raised_at >= ?2)
               AND (?3 IS NULL OR d.raised_at <= ?3)
             ORDER BY COALESCE(p.slug, d.product_id) ASC, d.raised_at ASC, d.id ASC",
        )?;
        let rows = stmt.query_map(
            params![filter.product, filter.since_epoch_s, filter.until_epoch_s],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                ))
            },
        )?;

        let mut per_product: BTreeMap<(String, String, String), BucketAccumulator> = BTreeMap::new();
        let mut totals = BucketAccumulator::default();
        for row in rows {
            let (
                product_id,
                product_name,
                product_slug,
                decision_task_id,
                trigger_a,
                trigger_b,
                trigger_c,
                trigger_d,
                answer,
                raised_at,
                answered_at,
            ) = row?;
            let stats_row = StatsRow {
                decision_task_id,
                triggers: [trigger_a, trigger_b, trigger_c, trigger_d],
                answer,
                raised_at,
                answered_at,
            };
            per_product
                .entry((product_slug, product_id, product_name))
                .or_default()
                .record(&stats_row);
            totals.record(&stats_row);
        }

        let products = per_product
            .into_iter()
            .map(
                |((product_slug, product_id, product_name), acc)| ReviewScopeProductStats {
                    product_id,
                    product_name,
                    product_slug,
                    stats: acc.finish(),
                },
            )
            .collect();

        Ok(ReviewScopeStatsReport {
            since_epoch_s: filter.since_epoch_s,
            until_epoch_s: filter.until_epoch_s,
            products,
            totals: totals.finish(),
            rows: crate::review_scope_report::review_scope_finding_rows(&conn, filter)?,
        })
    }

    /// File one Needs Attention decision for this round's scope-expanding findings.
    /// Idempotent on `pr_review:scope:<cycle_root_id>:<proposal_id>`.
    pub(crate) fn raise_review_scope_gate_decision(
        &self,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
        pr_number: i64,
        pr_url: &str,
        findings: &[ConsolidatedFinding],
    ) -> Result<(Task, Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>)> {
        anyhow::ensure!(
            !findings.is_empty(),
            "scope-gate decision requires at least one finding"
        );
        let created_via = created_via_for_decision(cycle_root_id, proposal_id);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = live_task_for_created_via(&tx, &created_via)? {
            return Ok((existing, Vec::new()));
        }
        let ids = canonical_finding_ids(findings);
        // The work item that owns the PR is the cycle root; fall back to the
        // task the review ran against if the root row cannot be read.
        let owner = query_task(&tx, cycle_root_id)?.unwrap_or_else(|| origin.clone());
        let pr_title = recorded_pr_title(&tx, &[origin.id.as_str(), cycle_root_id])?;
        let name = decision_title(pr_number, pr_title.as_deref().unwrap_or(&owner.name));
        let question_text = question_text(pr_number, findings.len());
        let chore = insert_chore_with_project_in_tx(
            &tx,
            CreateChoreInput::builder()
                .product_id(origin.product_id.clone())
                .name(name)
                .description(decision_chore_description(findings)?)
                .created_via(created_via)
                .autostart(false)
                .force_duplicate(true)
                .maybe_origin_task_short_id(owner.short_id)
                .origin_pr_number(pr_number)
                .maybe_repo_remote_url(origin.repo_remote_url.clone())
                .build(),
            origin.project_id.as_deref(),
        )?;
        let now = now_string();
        let raised_at = now.parse::<i64>().unwrap_or(0);
        let review_round = origin.review_cycle.saturating_add(1);
        for (finding_id, finding) in ids.iter().zip(findings) {
            let scope_reason = finding.scope_reason.as_deref().unwrap_or("A");
            let (trigger_a, trigger_b, trigger_c, trigger_d) = trigger_flags(scope_reason);
            tx.execute(
                "INSERT OR IGNORE INTO pr_review_scope_decisions
                 (id, product_id, work_item_id, decision_task_id, proposal_id, pr_number, review_round,
                  finding_id, finding_file, finding_title, finding_key, severity, scope_reason,
                  trigger_a, trigger_b, trigger_c, trigger_d, answer, raised_at, answered_at, pr_url, pr_title)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, NULL, ?20, ?21)",
                params![
                    next_id("rsd"),
                    origin.product_id,
                    cycle_root_id,
                    chore.id,
                    proposal_id,
                    pr_number,
                    review_round,
                    finding_id,
                    finding.file.trim(),
                    finding.title.trim(),
                    finding_identity_key(&finding.file, &finding.title),
                    finding.severity.as_str(),
                    scope_reason,
                    trigger_a,
                    trigger_b,
                    trigger_c,
                    trigger_d,
                    ANSWER_UNANSWERED,
                    raised_at,
                    non_empty(pr_url),
                    pr_title.as_deref().and_then(non_empty),
                ],
            )?;
        }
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
            text: question_text.clone(),
            answer_type: scope_answer_type(
                findings,
                &ids,
                OperatorQuestionSubject {
                    pr_number: Some(pr_number),
                    pr_url: non_empty(pr_url),
                    work_item_id: Some(owner.id.clone()),
                    work_item_name: non_empty(&owner.name),
                },
            ),
            explanation: question_explanation(findings.len()),
        };
        let attentions = insert_scope_question(&tx, &chore.id, &execution.id, proposal_id, &question)?;
        park_decision_chore(&tx, &chore.id, &question_text)?;
        let parked = query_task(&tx, &chore.id)?.context("missing scope-gate chore after park")?;
        tx.commit()?;
        Ok((parked, attentions))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_raise_review_scope_gate_decision(
        &self,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
        pr_number: i64,
        pr_url: &str,
        findings: &[ConsolidatedFinding],
    ) -> Result<Task> {
        self.raise_review_scope_gate_decision(origin, cycle_root_id, proposal_id, pr_number, pr_url, findings)
            .map(|(task, _)| task)
    }

    pub(crate) fn answer_review_scope_gate_in_tx(
        &self,
        ctx: &mut ScopeGateTx<'_, '_>,
        task: &Task,
        question: &OperatorQuestionView,
        choices: &BTreeMap<String, String>,
        now: &str,
        answered_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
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
        let findings = findings_from_decision_description(&task.description)?;
        let ids = canonical_finding_ids(&findings);

        let mut in_scope_findings = Vec::new();
        let mut follow_up_findings = Vec::new();
        let answered_epoch = answered_at.timestamp();
        for (finding_id, finding) in ids.iter().zip(&findings) {
            let choice = choices
                .get(finding_id)
                .ok_or_else(|| anyhow::anyhow!("missing review scope-gate choice for `{finding_id}`"))?;
            let answer_code = answer_code_for_choice(choice)?;
            ctx.tx.execute(
                "UPDATE pr_review_scope_decisions
                 SET answer = ?1, answered_at = ?2
                 WHERE proposal_id = ?3 AND finding_id = ?4",
                params![answer_code, answered_epoch, proposal_id, finding_id],
            )?;
            match answer_code {
                ANSWER_IN_SCOPE => in_scope_findings.push(finding.clone()),
                ANSWER_FOLLOW_UP => follow_up_findings.push(finding.clone()),
                ANSWER_DROPPED => {}
                _ => unreachable!(),
            }
        }

        let timestamp = answered_at.format("%Y-%m-%d %H:%M UTC").to_string();
        let block = recorded_decision_block(question, &findings, &ids, choices, &timestamp);
        let description = format!("{}{block}", parent.description);
        crate::description_guard::validate_description_update(&parent.description, &description, false)?;
        ctx.tx.execute(
            "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1 AND deleted_at IS NULL",
            params![parent.id, description, now],
        )?;

        let mut updated_parent = parent.clone();
        updated_parent.description = description;
        let accepted_scope_task = if !in_scope_findings.is_empty() {
            self.materialize_held_scope_findings(
                ctx,
                &updated_parent,
                cycle_root_id,
                proposal_id,
                CHOICE_IN_SCOPE,
                &in_scope_findings,
            )?
        } else {
            None
        };
        if !follow_up_findings.is_empty() {
            self.materialize_held_scope_findings(
                ctx,
                &updated_parent,
                cycle_root_id,
                proposal_id,
                CHOICE_FOLLOW_UP,
                &follow_up_findings,
            )?;
        }
        let ordinary_outcome =
            self.maybe_materialize_unminted_ordinary_findings_in_tx(ctx, &updated_parent, cycle_root_id, proposal_id)?;
        reconcile_verdict_after_scope_answer_in_tx(
            ctx.tx,
            proposal_id,
            ordinary_outcome,
            accepted_scope_task.as_ref(),
        )?;
        Ok(())
    }

    fn maybe_materialize_unminted_ordinary_findings_in_tx(
        &self,
        ctx: &mut ScopeGateTx<'_, '_>,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
    ) -> Result<OrdinaryFindingsMaterialization> {
        struct WarrantedVerdictRow {
            id: String,
            head_sha: Option<String>,
            batch_id: Option<String>,
            revision_task_id: Option<String>,
            revision_skip_reason: Option<String>,
            held_back_json: String,
        }
        let verdict_row = ctx
            .tx
            .query_row(
                "SELECT id, head_sha, batch_id, revision_task_id, revision_skip_reason, held_back_finding_ids_json
                 FROM pr_review_verdicts
                 WHERE proposal_id = ?1
                   AND revision_warranted = 1
                   AND gate_outcome = ?2",
                params![proposal_id, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS],
                |row| {
                    Ok(WarrantedVerdictRow {
                        id: row.get(0)?,
                        head_sha: row.get(1)?,
                        batch_id: row.get(2)?,
                        revision_task_id: row.get(3)?,
                        revision_skip_reason: row.get(4)?,
                        held_back_json: row.get(5)?,
                    })
                },
            )
            .optional()?;
        let Some(WarrantedVerdictRow {
            id: verdict_id,
            head_sha: verdict_head_sha,
            batch_id,
            revision_task_id: existing_revision_id,
            revision_skip_reason,
            held_back_json,
        }) = verdict_row
        else {
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        };
        if existing_revision_id.is_some() {
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        }
        if revision_skip_reason
            .as_deref()
            .is_some_and(|reason| !crate::review_verdicts::is_deferred_revision_skip_reason(reason))
        {
            // Initial verdict application already evaluated ordinary findings
            // under the batch's effective severity bar and recorded a non-deferred
            // skip reason (for example `all qualifying findings held for review
            // scope decision` when a post-merge high-severity bar excluded lower
            // ordinary findings). Do not bypass that bar here.
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        }
        let Some(proposal) = crate::proposals::find_worker_proposal_by_id(ctx.tx, proposal_id)? else {
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        };
        let payload: boss_protocol::ReviewVerdictProposalPayload = serde_json::from_str(&proposal.payload_json)?;
        let verdict: boss_pr_review::SupervisorVerdict = serde_json::from_value(payload.verdict)?;
        let (phase, explicit) = batch_id
            .as_deref()
            .and_then(|id| {
                ctx.tx
                    .query_row(
                        "SELECT phase, explicit FROM pr_review_batches WHERE id = ?1",
                        [id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                    )
                    .optional()
                    .ok()
                    .flatten()
            })
            .map_or((verdict.phase, false), |(raw_phase, explicit)| {
                (
                    raw_phase
                        .parse::<boss_protocol::ReviewBatchPhase>()
                        .unwrap_or(verdict.phase),
                    explicit,
                )
            });
        let created_via = if phase == boss_protocol::ReviewBatchPhase::PostMerge {
            format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}")
        } else {
            format!("{CREATED_VIA_PR_REVIEW_PREFIX}{proposal_id}")
        };
        if let Some(existing) = existing_review_findings_work_item(ctx.tx, &created_via)? {
            return Ok(OrdinaryFindingsMaterialization::Materialized { task_id: existing.id });
        }
        if phase == boss_protocol::ReviewBatchPhase::PostMerge {
            // Post-merge follow-up severity gating depends on the feature-flag
            // experiment above storage; leave stranded post-merge verdicts for
            // `recover_unmaterialized_review_verdict`, which resolves the bar.
            return Ok(OrdinaryFindingsMaterialization::DeferredToRecovery {
                reason: crate::review_verdicts::format_deferred_revision_skip_reason(
                    "post-merge findings awaiting recovery sweep to apply severity bar",
                ),
            });
        }
        let stored_origin_head: Option<String> = ctx
            .tx
            .query_row(
                "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
                [cycle_root_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if phase == boss_protocol::ReviewBatchPhase::PreMerge
            && let (Some(current_head), Some(reviewed_head)) = (
                stored_origin_head.as_deref(),
                verdict_head_sha
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!verdict.target_sha.is_empty()).then_some(verdict.target_sha.as_str())),
            )
            && current_head != reviewed_head
        {
            let skip = format!("stale_head: PR head moved to {current_head} before findings revision could be created");
            ctx.tx.execute(
                "UPDATE pr_review_verdicts SET revision_skip_reason = ?2 WHERE id = ?1 AND revision_task_id IS NULL",
                params![verdict_id, skip],
            )?;
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        }
        let held_back_ids: Vec<String> = serde_json::from_str(&held_back_json).unwrap_or_default();
        let bar = if explicit {
            boss_pr_review::AlwaysOnCategoryBar::Any
        } else {
            boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove
        };
        let remaining = remaining_in_scope_findings_for_proposal(
            ctx.tx,
            cycle_root_id,
            proposal_id,
            &verdict,
            &held_back_ids,
            bar,
        )?;
        if remaining.findings.is_empty() {
            return Ok(OrdinaryFindingsMaterialization::NoRemainingFindings);
        }
        let mut ordinary_verdict = verdict.clone();
        ordinary_verdict.findings = remaining.findings;
        let review_result = ordinary_verdict.to_review_result();
        let origin_meta = ReviewOrigin {
            pr_number: origin
                .pr_url
                .as_deref()
                .and_then(stored_pr_number)
                .or(origin.origin_pr_number),
        };
        let previously_rejected_section = render_previously_rejected_section(&remaining.previously_rejected);
        let mut open_instructions = boss_pr_review::render_revision_instructions(&review_result, origin_meta);
        open_instructions.push_str(&previously_rejected_section);
        let mut closed_instructions = instructions_for_closed_origin(&origin.pr_url, &review_result, origin_meta);
        closed_instructions.push_str(&previously_rejected_section);
        let open_title = boss_pr_review::render_revision_title(origin_meta, review_result.findings.len());
        let closed_title = boss_pr_review::render_post_merge_followup_title(origin_meta, review_result.findings.len());
        match materialize_revision_or_closed_followup_in_tx(
            ctx,
            origin,
            cycle_root_id,
            ScopeRevisionTexts {
                created_via,
                open_title,
                closed_title,
                open_instructions,
                closed_instructions,
            },
        ) {
            Ok(task) => Ok(OrdinaryFindingsMaterialization::Materialized { task_id: task.id }),
            Err(error) => {
                // Leave the verdict eligible for the periodic recovery sweep if
                // the live PR-open check fails transiently while recording the
                // human's scope answer.
                tracing::warn!(
                    cycle_root_id,
                    proposal_id,
                    ?error,
                    "review_scope_gate: deferred remaining-findings revision creation to recovery sweep",
                );
                Ok(OrdinaryFindingsMaterialization::DeferredToRecovery {
                    reason: crate::review_verdicts::format_deferred_revision_skip_reason(&format!(
                        "revision creation failed: {error}"
                    )),
                })
            }
        }
    }

    fn materialize_held_scope_findings(
        &self,
        ctx: &mut ScopeGateTx<'_, '_>,
        origin: &Task,
        cycle_root_id: &str,
        proposal_id: &str,
        choice: &str,
        findings: &[ConsolidatedFinding],
    ) -> Result<Option<Task>> {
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
            // The PR under review is still open: the follow-up must wait for it
            // rather than edit the same files in parallel.
            let depends_on = crate::dep_helpers::unfinished_origin_dependency(ctx.tx, cycle_root_id)?;
            let followup = insert_review_findings_followup(
                ctx.tx,
                ReviewFindingsFollowupInsert::builder()
                    .depends_on(depends_on)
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
            return Ok(None);
        }
        let closed_title = boss_pr_review::render_post_merge_followup_title(origin_meta, findings.len());
        let closed_instructions = instructions_for_closed_origin(&origin.pr_url, &review_result, origin_meta);
        materialize_revision_or_closed_followup_in_tx(
            ctx,
            origin,
            cycle_root_id,
            ScopeRevisionTexts {
                created_via,
                open_title: title,
                closed_title,
                open_instructions: instructions,
                closed_instructions,
            },
        )
        .map(Some)
    }
}

struct ScopeRevisionTexts {
    created_via: String,
    open_title: String,
    closed_title: String,
    open_instructions: String,
    closed_instructions: String,
}

fn materialize_revision_or_closed_followup_in_tx(
    ctx: &mut ScopeGateTx<'_, '_>,
    origin: &Task,
    cycle_root_id: &str,
    texts: ScopeRevisionTexts,
) -> Result<Task> {
    let input = CreateRevisionInput::builder()
        .parent_task_id(cycle_root_id)
        .description(texts.open_instructions)
        .name(texts.open_title)
        .created_via(texts.created_via.clone())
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
        Ok(task) => Ok(task),
        Err(error) if origin_not_revisable(&error) => {
            let followup = insert_review_findings_followup(
                ctx.tx,
                ReviewFindingsFollowupInsert::builder()
                    .product_id(origin.product_id.clone())
                    .name(texts.closed_title)
                    .created_via(texts.created_via)
                    .description(texts.closed_instructions)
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
            Ok(followup)
        }
        Err(error) => Err(error),
    }
}

pub(crate) struct RemainingProposalFindings {
    pub findings: Vec<ConsolidatedFinding>,
    pub previously_rejected: Vec<HeldBackRejection>,
    pub accepted_scope_task: Option<Task>,
    pub skip_reason_when_empty: &'static str,
}

/// Remaining in-scope findings on `proposal_id` that have not been resolved or
/// held by a scope decision or silenced by a standing disposition.
pub(crate) fn remaining_in_scope_findings_for_proposal(
    conn: &Connection,
    cycle_root_id: &str,
    proposal_id: &str,
    verdict: &boss_pr_review::SupervisorVerdict,
    held_back_finding_ids: &[String],
    bar: boss_pr_review::AlwaysOnCategoryBar,
) -> Result<RemainingProposalFindings> {
    let mut stmt = conn.prepare(
        "SELECT finding_id, finding_key, answer
         FROM pr_review_scope_decisions
         WHERE proposal_id = ?1",
    )?;
    let rows = stmt.query_map(params![proposal_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut scope_by_id = HashMap::new();
    let mut scope_by_key = HashMap::new();
    let mut has_unanswered_scope = false;
    let mut has_any_scope = false;
    for row in rows {
        let (finding_id, finding_key, answer) = row?;
        has_any_scope = true;
        if answer == ANSWER_UNANSWERED {
            has_unanswered_scope = true;
        }
        scope_by_id.insert(finding_id, answer.clone());
        scope_by_key.insert(finding_key, answer);
    }

    let accepted_scope_task = live_task_for_created_via(conn, &format!("{CREATED_VIA_ACCEPTED_PREFIX}{proposal_id}"))?;
    let suppressed_keys = suppressed_keys_for_cycle(conn, cycle_root_id, Some(proposal_id))?;
    let standing_rejections = standing_rejections_for_cycle(conn, cycle_root_id)?;
    let held_back_set: HashSet<&str> = held_back_finding_ids.iter().map(String::as_str).collect();

    let mut candidate_ordinary = Vec::new();
    for finding in &verdict.findings {
        let id = finding.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if id.is_some_and(|id| held_back_set.contains(id)) {
            continue;
        }
        let key = finding_identity_key(&finding.file, &finding.title);
        let scope_answer = id
            .and_then(|id| scope_by_id.get(id))
            .or_else(|| finding.scope_expanding.then(|| scope_by_key.get(&key)).flatten());
        if let Some(answer) = scope_answer {
            if answer == ANSWER_IN_SCOPE && accepted_scope_task.is_none() {
                candidate_ordinary.push(finding.clone());
            }
            continue;
        }
        if finding.scope_expanding {
            continue;
        }
        candidate_ordinary.push(finding.clone());
    }

    let (mut findings, previously_rejected) = hold_back_standing_rejections(&candidate_ordinary, &standing_rejections);
    if bar == boss_pr_review::AlwaysOnCategoryBar::HighOrAbove {
        findings.retain(|finding| boss_pr_review::is_critical_or_high(&finding.severity));
    }

    let skip_reason_when_empty = if has_unanswered_scope {
        crate::review_verdicts::REVISION_SKIP_HELD_FOR_SCOPE_DECISION
    } else if has_any_scope {
        crate::review_verdicts::REVISION_SKIP_RESOLVED_BY_SCOPE_DECISION
    } else if !held_back_finding_ids.is_empty() || previously_rejected.iter().any(|row| row.silenced) {
        crate::review_verdicts::REVISION_SKIP_HELD_BACK_STANDING_DISPOSITIONS
    } else if bar == boss_pr_review::AlwaysOnCategoryBar::HighOrAbove && !verdict.findings.is_empty() {
        "findings below post-merge high-severity bar"
    } else if !suppressed_keys.is_empty() && !verdict.findings.is_empty() {
        crate::review_verdicts::REVISION_SKIP_COVERED_BY_PRIOR_SCOPE_DECISIONS
    } else {
        "no remaining in-scope findings to materialize"
    };

    Ok(RemainingProposalFindings {
        findings,
        previously_rejected,
        accepted_scope_task,
        skip_reason_when_empty,
    })
}

enum OrdinaryFindingsMaterialization {
    Materialized { task_id: String },
    NoRemainingFindings,
    DeferredToRecovery { reason: String },
}

fn reconcile_verdict_after_scope_answer_in_tx(
    tx: &rusqlite::Transaction<'_>,
    proposal_id: &str,
    ordinary_outcome: OrdinaryFindingsMaterialization,
    accepted_scope_task: Option<&Task>,
) -> Result<()> {
    match ordinary_outcome {
        OrdinaryFindingsMaterialization::DeferredToRecovery { reason } => {
            // Keep `revision_task_id` NULL and record a retryable `deferred: `
            // skip reason so the verdict stays in the recovery sweep index and
            // is never misclassified as `review_complete`.
            tx.execute(
                "UPDATE pr_review_verdicts
                 SET revision_skip_reason = ?2
                 WHERE proposal_id = ?1
                   AND revision_task_id IS NULL
                   AND (revision_skip_reason IS NULL
                        OR revision_skip_reason = ?3
                        OR revision_skip_reason GLOB 'deferred: *')",
                params![
                    proposal_id,
                    reason,
                    crate::review_verdicts::REVISION_SKIP_HELD_FOR_SCOPE_DECISION,
                ],
            )?;
            return Ok(());
        }
        OrdinaryFindingsMaterialization::Materialized { task_id } => {
            tx.execute(
                "UPDATE pr_review_verdicts
                 SET revision_task_id = ?2, revision_skip_reason = NULL
                 WHERE proposal_id = ?1 AND revision_task_id IS NULL",
                params![proposal_id, task_id],
            )?;
            return Ok(());
        }
        OrdinaryFindingsMaterialization::NoRemainingFindings => {
            if let Some(task) = accepted_scope_task {
                tx.execute(
                    "UPDATE pr_review_verdicts
                     SET revision_task_id = ?2, revision_skip_reason = NULL
                     WHERE proposal_id = ?1 AND revision_task_id IS NULL",
                    params![proposal_id, task.id],
                )?;
                return Ok(());
            }
        }
    }
    let has_unanswered: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pr_review_scope_decisions
             WHERE proposal_id = ?1 AND answer = 'unanswered'
         )",
        params![proposal_id],
        |row| row.get(0),
    )?;
    if !has_unanswered {
        tx.execute(
            "UPDATE pr_review_verdicts
             SET revision_skip_reason = ?2
             WHERE proposal_id = ?1
               AND revision_task_id IS NULL
               AND (revision_skip_reason IS NULL
                    OR revision_skip_reason = ?3
                    OR revision_skip_reason GLOB 'deferred: *')",
            params![
                proposal_id,
                crate::review_verdicts::REVISION_SKIP_RESOLVED_BY_SCOPE_DECISION,
                crate::review_verdicts::REVISION_SKIP_HELD_FOR_SCOPE_DECISION,
            ],
        )?;
    }
    Ok(())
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

    fn finding(id: &str, file: &str, title: &str, expanding: bool, reason: Option<&str>) -> ConsolidatedFinding {
        ConsolidatedFinding::builder()
            .id(id)
            .severity(ReviewFindingSeverity::High)
            .category(ReviewFindingCategory::Correctness)
            .confidence(ReviewFindingConfidence::High)
            .file(file)
            .title(title)
            .detail("detail")
            .sources(vec!["claude-1".to_owned()])
            .scope_expanding(expanding)
            .maybe_scope_reason(reason.map(str::to_owned))
            .build()
    }

    #[test]
    fn mixed_findings_split_and_never_suppress_ordinary_findings() {
        let findings = vec![
            finding("C1", "src/store.rs", "Dropped already", false, None),
            finding("C2", "src/store.rs", "Stored bouts would duplicate", true, Some("A+C")),
            finding("C3", "src/store.rs", "Dropped already", true, Some("B")),
            finding("C4", "src/other.rs", "Dropped already", true, Some("B")),
        ];
        let suppressed = HashSet::from([finding_identity_key("src/store.rs", "dropped   already")]);
        let partitioned = partition_findings(&findings, &suppressed);
        assert_eq!(partitioned.ordinary.len(), 1);
        assert_eq!(partitioned.ordinary[0].id.as_deref(), Some("C1"));
        assert_eq!(partitioned.scoped.len(), 2);
        assert_eq!(partitioned.scoped[0].id.as_deref(), Some("C2"));
        assert_eq!(partitioned.scoped[1].id.as_deref(), Some("C4"));
    }

    #[test]
    fn recorded_scope_disposition_holds_back_a_high_re_raise_that_a_rejection_would_not() {
        let mut standing = StandingRejection {
            finding_id: "C1".into(),
            title: "Case left without a hunk".into(),
            file: "src/lib.rs".into(),
            evidence: "mono#3780 landed the hunk at src/lib.rs:42".into(),
            disposition: "already_handled".into(),
            severity: "high".into(),
            owner_answer: None,
            resolution_rationale: None,
        };
        let repeat = finding("C9", "src/lib.rs", "Case left without a hunk", false, None);

        let (ordinary, held) =
            hold_back_standing_rejections(std::slice::from_ref(&repeat), std::slice::from_ref(&standing));
        assert_eq!(
            ordinary.len(),
            1,
            "an unconfirmed high rejection does not silence a re-raise"
        );
        assert!(!held[0].silenced);

        standing.disposition = "scope_disposition".into();
        standing.resolution_rationale = Some("The hunk already landed in mono#3780".into());
        let (ordinary, held) = hold_back_standing_rejections(&[repeat], std::slice::from_ref(&standing));
        assert!(
            ordinary.is_empty(),
            "a recorded scope disposition satisfies the finding"
        );
        assert!(held[0].silenced);
        let section = render_previously_rejected_section(&held);
        assert!(
            section.contains("## Previously resolved findings"),
            "a recorded scope disposition is not a rejection: {section}"
        );
        assert!(
            section.contains("resolved by a recorded scope disposition")
                || section.contains("matching scope disposition"),
            "{section}"
        );
        assert!(
            section.contains("Required rationale: The hunk already landed in mono#3780"),
            "{section}"
        );
        let attention = render_held_back_attention_body(&held);
        assert!(
            attention.contains("already resolved by a recorded scope disposition"),
            "{attention}"
        );
        assert!(!attention.contains("previously rejected findings"), "{attention}");
    }

    #[test]
    fn standing_rejection_holds_back_a_re_raise_without_new_evidence() {
        let standing = vec![StandingRejection {
            finding_id: "C1".into(),
            title: "Unchecked index".into(),
            file: "src/lib.rs".into(),
            evidence: "src/lib.rs:12 already bounds the index".into(),
            disposition: "rejected_premise".into(),
            severity: "high".into(),
            owner_answer: Some(ANSWER_CONFIRMED.into()),
            resolution_rationale: None,
        }];
        let repeat = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        let fresh = finding("C8", "src/other.rs", "New defect", false, None);
        let (ordinary, held) = hold_back_standing_rejections(&[repeat, fresh.clone()], &standing);
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0].id.as_deref(), Some("C8"));
        assert_eq!(held.len(), 1);
        assert!(!held[0].included_with_new_evidence);
        assert!(held[0].silenced);
        assert!(
            render_previously_rejected_section(&held).contains("src/lib.rs:12 already bounds the index"),
            "held-back section must include the stored evidence"
        );

        let mut with_new_evidence = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        with_new_evidence.detail = "New evidence: the guard at src/lib.rs:12 no longer holds after the rewrite.".into();
        let (ordinary, held) = hold_back_standing_rejections(&[with_new_evidence], &standing);
        assert_eq!(ordinary.len(), 1, "new evidence keeps the finding in the revision");
        assert_eq!(held.len(), 1);
        assert!(held[0].included_with_new_evidence);
        assert!(!held[0].silenced);

        let mut multiline = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        multiline.detail =
            "New evidence:\nThe guard at src/lib.rs:12 was removed; an empty input panics at line 18.".into();
        let (ordinary, held) = hold_back_standing_rejections(&[multiline], &standing);
        assert_eq!(
            ordinary.len(),
            1,
            "a New evidence: body on the next line may contain file:line colons"
        );
        assert!(held[0].included_with_new_evidence);
        assert!(!held[0].silenced);

        let mut prompt_compliant = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        prompt_compliant.detail =
            "src/lib.rs:12 now removes the bounds check the worker cited; an empty input panics at line 18.".into();
        let (ordinary, held) = hold_back_standing_rejections(&[prompt_compliant], &standing);
        assert!(
            ordinary.is_empty(),
            "a file:line without a New evidence: label is held back"
        );
        assert_eq!(held.len(), 1);
        assert!(held[0].silenced);

        let mut negated = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        negated.detail = "no new evidence; the same issue remains".into();
        let (ordinary, held) = hold_back_standing_rejections(&[negated], &standing);
        assert!(ordinary.is_empty(), "a negated 'no new evidence' phrase must not pass");
        assert!(held[0].silenced);

        let mut labelled_none = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        labelled_none.detail = "New evidence: none".into();
        let (ordinary, held) = hold_back_standing_rejections(&[labelled_none], &standing);
        assert!(ordinary.is_empty(), "New evidence: none is a negation");
        assert!(held[0].silenced);

        let unconfirmed = vec![StandingRejection {
            finding_id: "C1".into(),
            title: "Unchecked index".into(),
            file: "src/lib.rs".into(),
            evidence: "src/lib.rs:12 already bounds the index".into(),
            disposition: "rejected_premise".into(),
            severity: "high".into(),
            owner_answer: None,
            resolution_rationale: None,
        }];
        let unconfirmed_repeat = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        let (ordinary, held) = hold_back_standing_rejections(&[unconfirmed_repeat], &unconfirmed);
        assert_eq!(
            ordinary.len(),
            1,
            "unconfirmed high rejections must not silence a re-raise"
        );
        assert_eq!(held.len(), 1);
        assert!(!held[0].silenced);
        assert!(!held[0].included_with_new_evidence);
    }

    #[test]
    fn evidence_label_accepts_markdown_and_negative_facts() {
        for detail in [
            "**New evidence:** src/lib.rs:12 now panics.",
            "- New evidence: src/lib.rs:12 now panics.",
            "> __New evidence:__ src/lib.rs:12 now panics.",
            "The implementation changed. New evidence: src/lib.rs:12 now panics.",
            "New evidence: No bounds check remains at src/lib.rs:12; an empty input panics at line 18.",
            "New evidence: Not all callers check the index.",
            "New evidence: None of the callers check the index.",
        ] {
            assert!(detail_states_new_evidence(detail), "{detail}");
        }
        for detail in [
            "New evidence: none",
            "New evidence: n/a",
            "New evidence: no new evidence.",
            "**No new evidence:** same issue.",
            "no new evidence; the same issue remains",
        ] {
            assert!(!detail_states_new_evidence(detail), "{detail}");
        }
    }

    #[test]
    fn unconfirmed_medium_rejection_does_not_silence_critical_reraise() {
        let prior = StandingRejection {
            finding_id: "C1".into(),
            title: "Unchecked index".into(),
            file: "src/lib.rs".into(),
            evidence: "bounds checked".into(),
            disposition: "rejected_premise".into(),
            severity: "medium".into(),
            owner_answer: None,
            resolution_rationale: None,
        };
        let mut repeat = finding("C9", "src/lib.rs", "Unchecked index", false, None);
        repeat.severity = ReviewFindingSeverity::Critical;
        let (ordinary, held) = hold_back_standing_rejections(&[repeat], &[prior]);
        assert_eq!(ordinary.len(), 1);
        assert!(!held[0].silenced);
    }

    #[test]
    fn median_handles_empty_odd_and_even_inputs() {
        assert_eq!(compute_median(&mut []), None);
        assert_eq!(compute_median(&mut [42]), Some(42));
        assert_eq!(compute_median(&mut [300, 10, 100]), Some(100));
        assert_eq!(compute_median(&mut [400, 10, 100, 200]), Some(150));
    }

    #[test]
    fn created_via_encodes_cycle_root_and_proposal() {
        let value = created_via_for_decision("task_abc", "wp_1");
        assert_eq!(value, "pr_review:scope:task_abc:wp_1");
        assert_eq!(parse_cycle_root_from_created_via(&value), Some("task_abc"));
        assert!(value.starts_with(CREATED_VIA_PREFIX));
        assert!(!value.starts_with(CREATED_VIA_ACCEPTED_PREFIX));
        assert_eq!(
            binds_pr_lifecycle_sql("t.created_via"),
            "(t.created_via NOT LIKE 'pr_review:scope:%' AND t.created_via NOT LIKE 'merge_intent:decision:%')"
        );
    }

    #[test]
    fn decision_title_names_the_pr_and_truncates_a_long_pr_title() {
        assert_eq!(
            decision_title(7, "  Add repechage brackets "),
            "Scope decision for PR #7: Add repechage brackets"
        );
        assert_eq!(decision_title(7, "   "), "Scope decision for PR #7");
        let long = "x".repeat(TITLE_NAME_MAX_CHARS + 20);
        let title = decision_title(7, &long);
        assert_eq!(
            title,
            format!("Scope decision for PR #7: {}…", "x".repeat(TITLE_NAME_MAX_CHARS))
        );
    }

    #[test]
    fn question_text_and_explanation_name_the_pr_and_agree_on_count() {
        assert_eq!(
            question_text(9, 1),
            "A review finding goes beyond what PR #9 set out to do. What should happen to it?"
        );
        assert_eq!(
            question_text(9, 3),
            "3 review findings go beyond what PR #9 set out to do. What should happen to each?"
        );
        let one = question_explanation(1);
        let many = question_explanation(3);
        assert!(one.starts_with("This finding was left out of the automatic revision."));
        assert!(many.starts_with("These findings were left out of the automatic revision."));
        for text in [&one, &many] {
            assert!(!text.contains("goes beyond") && !text.contains("go beyond") && !text.contains("found a"));
            assert!(text.contains("does not block"));
        }
    }

    #[test]
    fn three_findings_become_plain_items_that_keep_ids_as_answer_keys() {
        let findings = vec![
            finding("C4", "src/a.rs", "Backfill stored rows", true, Some("B")),
            finding("C5", "", "Document the new flag", true, Some("A+C")),
            finding("C6", "src/c.rs", "Rename the table", true, None),
        ];
        let ids = canonical_finding_ids(&findings);
        let subject = OperatorQuestionSubject {
            pr_number: Some(9),
            ..Default::default()
        };
        let OperatorAnswerType::PerItemChoice {
            items,
            choices,
            subject: carried,
            ..
        } = scope_answer_type(&findings, &ids, subject.clone())
        else {
            panic!("scope decisions are per-item choices");
        };
        assert_eq!(choices, vec![CHOICE_IN_SCOPE, CHOICE_OUT_OF_SCOPE, CHOICE_FOLLOW_UP]);
        assert_eq!(
            items.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            vec!["C4", "C5", "C6"]
        );
        assert_eq!(
            items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>(),
            vec!["Backfill stored rows", "Document the new flag", "Rename the table"]
        );
        assert_eq!(carried, Some(subject));
        assert_eq!(items[0].file.as_deref(), Some("src/a.rs"));
        assert_eq!(items[1].file, None, "a finding with no file carries none");
        assert!(items.iter().all(|item| item.detail.as_deref() == Some("detail")));
        for item in &items {
            for token in ["[A", "[B", "[C", "C4 ", "C5 ", "C6 "] {
                assert!(!item.label.contains(token), "label {:?} leaks {token:?}", item.label);
            }
        }
    }
}
