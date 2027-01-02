//! Storage wiring for convergence history and the existing owner-choice flow.

use super::*;

const FLAG: &str = boss_feature_flags::PROJECT_PLAN_CONVERGENCE_REVIEW_FLAG;

pub(super) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

const SUMMARIES_FLAG: &str = boss_feature_flags::PROJECT_PLAN_DECISION_SUMMARIES_FLAG;

pub(super) fn summaries_required(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [SUMMARIES_FLAG], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

impl WorkDb {
    pub fn set_project_plan_decision_summaries(&self, enabled: bool) -> Result<()> {
        self.set_metadata(SUMMARIES_FLAG, if enabled { "true" } else { "false" })
    }

    pub fn set_project_plan_convergence_review(&self, enabled: bool) -> Result<()> {
        self.set_metadata(FLAG, if enabled { "true" } else { "false" })
    }

    pub fn project_plan_convergence_review_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        enabled(&conn)
    }

    pub fn project_plan_convergence_guidance(&self, event: &GatekeeperEvent) -> Result<String> {
        if event.trigger_kind != GatekeeperTriggerKind::ProjectPlanReview {
            return Ok(String::new());
        }
        let conn = self.connect()?;
        if !enabled(&conn)? {
            return Ok(String::new());
        }
        let payload = serde_json::from_str(&event.original_payload_json)?;
        Ok(boss_plan_review::guidance::convergence_guidance(&payload, true).to_owned())
    }

    /// Enrich events queued before an upgrade too, keeping all worker material
    /// inside the coordinator's ordinary evidence fence.
    pub fn project_plan_review_evidence(&self, event: &GatekeeperEvent) -> Result<String> {
        if event.trigger_kind != GatekeeperTriggerKind::ProjectPlanReview {
            return Ok(event.original_payload_json.clone());
        }
        let conn = self.connect()?;
        if !enabled(&conn)? {
            return Ok(event.original_payload_json.clone());
        }
        let mut payload: serde_json::Value = serde_json::from_str(&event.original_payload_json)?;
        if let Some(history) = payload.get("prior_rounds") {
            let history: Vec<ProjectPlanReviewRound> = serde_json::from_value(history.clone())?;
            payload["prior_rounds"] = serde_json::to_value(history_with_sizes(&conn, &history)?)?;
        }
        if let Some(plan) = payload.get("plan") {
            let plan: ProjectPlan = serde_json::from_value(plan.clone())?;
            payload["current_plan_size"] = serde_json::to_value(boss_plan_review::plan_size(&plan))?;
        }
        Ok(payload.to_string())
    }
}

/// Older review records have no footprint, but their immutable event payload
/// contains the reviewed plan. Never substitute today's plan for a missing one.
pub(super) fn history_with_sizes(
    conn: &Connection,
    history: &[ProjectPlanReviewRound],
) -> Result<Vec<ProjectPlanReviewRound>> {
    let mut history = history.to_vec();
    for round in &mut history {
        if round.plan_size.is_some() {
            continue;
        }
        let Some(event_id) = &round.event_id else {
            continue;
        };
        let payload: Option<String> = conn
            .query_row(
                "SELECT original_payload_json FROM gatekeeper_events WHERE id = ?1",
                [event_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = payload {
            let payload: serde_json::Value = serde_json::from_str(&payload)?;
            if let Some(plan) = payload.get("plan") {
                let plan: ProjectPlan = serde_json::from_value(plan.clone())?;
                round.plan_size = Some(boss_plan_review::plan_size(&plan));
            }
        }
    }
    Ok(history)
}

pub(super) fn recovered_card(
    conn: &Connection,
    stored: &ProjectPlanRecord,
    closed: bool,
) -> Result<Option<PlanOwnerCard>> {
    if !enabled(conn)? {
        return Ok(None);
    }
    Ok(stored
        .review
        .history
        .last()
        .and_then(|round| round.convergence.as_ref())
        .map(|assessment| {
            let human_steps = super::merge_signoff::in_scope_human_steps(&stored.plan);
            owner_card(assessment, &stored.review.findings, closed, &human_steps)
        }))
}

/// The convergence decision card, for both the first raise and recovery.
/// Human-step text is plan/owner data, so the card contract is checked against
/// the fixed frame without it: a title or action must not trip the contract.
pub(super) fn owner_card(
    assessment: &boss_protocol::ProjectPlanConvergence,
    findings: &[String],
    closed: bool,
    human_steps: &[boss_protocol::DesignPlanHumanStep],
) -> PlanOwnerCard {
    PlanOwnerCard::with_contract_frame(
        boss_plan_review::convergence_card_with_human_steps(assessment, findings, closed, human_steps),
        boss_plan_review::convergence_card(assessment, findings, closed),
    )
}
