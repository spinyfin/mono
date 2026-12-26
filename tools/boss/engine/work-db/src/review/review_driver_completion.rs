//! Finish a quota-stranded batch using all accepted leaf evidence. No finding
//! is rejected or silently omitted when a consolidating driver cannot run.
use anyhow::{Context, Result};
use boss_protocol::{
    ExecutionStatus, ReviewBatch, ReviewBatchMemberStatus, ReviewBatchStatus, ReviewReportProposalPayload,
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::review_driver_recovery as recovery;
use crate::{PendingEvents, now_string, query_execution};

pub(super) fn finish_if_all_held(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    pending: &mut PendingEvents,
) -> Result<bool> {
    if !matches!(
        batch.status,
        ReviewBatchStatus::Collecting | ReviewBatchStatus::Supervising
    ) || batch.single_reviewer
    {
        return Ok(false);
    }
    let members = crate::review_batches::review_batch_members_in(tx, &batch.id)?;
    let reports: Vec<_> = members
        .iter()
        .filter(|m| m.status == ReviewBatchMemberStatus::Reported && m.role.leaf_driver_slug().is_some())
        .collect();
    if reports.is_empty() {
        return Ok(false);
    }
    let mut held = Vec::new();
    for member in &members {
        if members
            .iter()
            .any(|other| other.role == member.role && other.attempt > member.attempt)
        {
            continue;
        }
        if member.status == ReviewBatchMemberStatus::Reported || member.status == ReviewBatchMemberStatus::Failed {
            continue;
        }
        let Some(id) = member.execution_id.as_deref() else {
            return Ok(false);
        };
        let Some(exec) = query_execution(tx, id)? else {
            return Ok(false);
        };
        if member.status == ReviewBatchMemberStatus::Pending
            && exec.status == ExecutionStatus::Cancelled
            && recovery::explicit_cancel(tx, id)?
        {
            held.push((
                member,
                "Reviewer cancelled by operator".to_owned(),
                "execution cancelled".to_owned(),
            ));
            continue;
        }
        if member.status != ReviewBatchMemberStatus::Pending
            || exec.status != ExecutionStatus::Ready
            || exec.started_at.is_some()
        {
            return Ok(false);
        }
        match recovery::resolve(tx, member, id) {
            Ok(_) => return Ok(false),
            Err(error) => {
                let Some(wait) = error.downcast_ref::<crate::DriverAllocationWait>() else {
                    return Err(error);
                };
                if !recovery::long_hold(tx, &member.requested_driver, wait)? {
                    return Ok(false);
                }
                held.push((
                    member,
                    recovery::hold_summary(tx, &member.requested_driver, wait)?,
                    error.to_string(),
                ));
            }
        }
    }
    if held.is_empty() {
        return Ok(false);
    }
    let mut findings = Vec::new();
    let mut summaries = Vec::new();
    for member in &reports {
        let Some(proposal_id) = member.report_proposal_id.as_deref() else {
            return Ok(false);
        };
        // Report acceptance advances quorum before inserting its proposal row.
        // The next reconciliation sees it; never manufacture missing evidence.
        let Some(raw): Option<String> = tx
            .query_row(
                "SELECT payload_json FROM worker_proposals WHERE id=?1",
                [proposal_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let payload: ReviewReportProposalPayload = serde_json::from_str(&raw)?;
        let report: boss_pr_review::ReviewerReport = serde_json::from_value(payload.report)?;
        summaries.push(format!("{}: {}", member.requested_driver, report.summary));
        for finding in report.findings {
            let id = finding.id.context("accepted leaf finding has no id")?;
            findings.push(
                boss_pr_review::ConsolidatedFinding::builder()
                    .id(format!("C{}", findings.len() + 1))
                    .severity(finding.severity)
                    .category(finding.category)
                    .confidence(finding.confidence)
                    .file(finding.file)
                    .maybe_location(finding.location)
                    .title(finding.title)
                    .required_changes(finding.required_changes)
                    .detail(format!(
                        "{}\nImpact: {}\nSuggested fix: {}\nEvidence: {}\nNeeds runtime verification: {}",
                        finding.problem,
                        finding.impact,
                        finding.suggested_fix,
                        finding.static_evidence,
                        finding.needs_runtime_verification
                    ))
                    .sources(vec![id])
                    .build(),
            );
        }
    }
    let summary = format!(
        "Review finished with {} completed reviewer(s); remaining drivers unavailable. All reported findings retained without additional consolidation.\n{}",
        reports.len(),
        summaries.join("\n")
    );
    let mut verdict = boss_pr_review::SupervisorVerdict::builder()
        .batch_id(&batch.id)
        .pr_url(&batch.pr_url)
        .target_sha(&batch.target_sha)
        .phase(batch.phase)
        .summary(summary)
        .revision_warranted(false)
        .findings(findings)
        .contradictions(vec![])
        .build();
    verdict.revision_warranted = boss_pr_review::passes_severity_gate(&verdict.to_review_result());
    let payload = boss_protocol::ReviewVerdictProposalPayload {
        batch_id: batch.id.clone(),
        verdict: serde_json::to_value(verdict)?,
    };
    let proposal = crate::next_id("prp");
    let now = now_string();
    // The engine synthesizes this verdict; no reviewer authored it. The
    // proposal row needs an owning execution, so it borrows the first
    // completed leaf's, and the synthesis is recorded as a driver event (and
    // by the `driver-recovery-` idempotency key and the summary text).
    recovery::record(
        tx,
        reports[0],
        "verdict_synthesized",
        &format!(
            "Engine synthesized the review verdict from {} completed reviewer(s)",
            reports.len()
        ),
        &proposal,
    )?;
    tx.execute(
        "INSERT INTO worker_proposals(id,execution_id,work_item_id,kind,payload_json,idempotency_key,state,created_at)
        VALUES (?1,?2,?3,'review_verdict',?4,?5,'proposed',?6)",
        params![
            proposal,
            reports[0].execution_id,
            batch.cycle_root_id,
            serde_json::to_string(&payload)?,
            format!("driver-recovery-{}", batch.id),
            now
        ],
    )?;
    for (member, reason, diagnostics) in held {
        let summary = format!(
            "Reviewer dropped ({}): {reason}; review finished with completed members",
            member.requested_driver
        );
        recovery::record(tx, member, "dropped", &summary, &diagnostics)?;
        tx.execute(
            "UPDATE pr_review_batch_members SET status='failed', terminal_at=?2, updated_at=?2 WHERE id=?1",
            params![member.id, now],
        )?;
        if let Some(id) = &member.execution_id {
            let updated = tx.execute(
                "UPDATE work_executions SET status='cancelled', finished_at=?2, dispatch_wait_reason=?3,
                dispatch_not_before=NULL, dispatch_not_before_source=NULL WHERE id=?1 AND status='ready'",
                params![id, now, summary],
            )?;
            if updated == 0 {
                continue;
            }
            if let Some(exec) = query_execution(tx, id)? {
                if crate::terminal_run_closure::enabled(tx)? {
                    crate::stage_execution_terminal(pending, tx, id, &exec.work_item_id)?;
                } else {
                    crate::stage_execution_status_changed(pending, &exec);
                }
            }
        }
    }
    tx.execute(
        "UPDATE pr_review_batches SET status='applying', final_verdict_proposal_id=?2, quota_parked_reason=NULL,
        quota_parked_until=NULL, updated_at=?3 WHERE id=?1",
        params![batch.id, proposal, now],
    )?;
    Ok(true)
}
