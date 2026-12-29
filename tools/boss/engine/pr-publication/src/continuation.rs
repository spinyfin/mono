//! Carries PRs delivered ahead of their CI to the point where the work may
//! move on.
//!
//! Like draft publication this takes observations a caller already holds and
//! starts no loop. It only decides what the current head shows; fixing a
//! failure stays with the CI watch, and admitting the owed review with the
//! caller.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use boss_engine_storage_values::attention_kinds::PR_CI_CONTINUATION_STALLED;
use boss_observation_contracts::ci_observations::CiCompleteness;
use boss_observation_contracts::{OpenPrMergeability, PrLifecycleProbe, PrLifecycleState};
use boss_work_db::{CiContinuation, CiContinuationState};

use crate::continuation_diagnostics::{self as diagnostics, HeadVerdict};
use crate::github::publication_target;
use crate::{DraftPrPublisher, RequiredChecks, RequiredContexts, TARGET_READ_TIMEOUT, required_checks};

/// How long a head may sit unsettled, with no run working on it, before a
/// person is told.
pub const CI_STALL_SECS: i64 = 2 * 60 * 60;

/// What a pass established.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ContinuationReport {
    /// Holds whose checks passed and whose review the caller must now admit,
    /// then mark finished.
    pub review_due: Vec<CiContinuation>,
    /// `(product_id, work_item_id)` of items whose card changed.
    pub changed_items: Vec<(String, String)>,
}

impl ContinuationReport {
    fn changed(&mut self, row: &CiContinuation) {
        self.changed_items
            .push((row.product_id.clone(), row.work_item_id.clone()));
    }
}

impl DraftPrPublisher<'_> {
    pub async fn reconcile_ci_continuations(
        &self,
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        now: i64,
    ) -> ContinuationReport {
        self.reconcile_ci_continuations_for(probes, None, now).await
    }

    /// Reconcile open CI continuations against `probes`. When `expected_urls`
    /// is `Some`, only those URLs are treated as missing a probe if absent from
    /// `probes`, avoiding false `probe_absent` diagnostics on targeted passes.
    pub async fn reconcile_ci_continuations_for(
        &self,
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        expected_urls: Option<&HashSet<String>>,
        now: i64,
    ) -> ContinuationReport {
        let mut report = ContinuationReport::default();
        match self.db.retire_finished_ci_continuations() {
            Ok(retired) => {
                for row in retired {
                    self.clear_stall(&row, &mut report);
                    report.changed(&row);
                }
            }
            Err(error) => tracing::warn!(?error, "could not retire finished CI continuations"),
        }
        let rows = match self.db.open_ci_continuations() {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(?error, "could not read CI continuations");
                return report;
            }
        };
        self.db.retain_ci_continuation_diagnostics(&rows);
        for row in rows {
            // A parked card gets no reactions; the next pass after an un-park
            // judges whatever its head shows then.
            if self.db.is_parked_or_assume_not(&row.work_item_id, "ci continuation") {
                diagnostics::held(self.db, &row, None, &row.head, "parked", &());
                continue;
            }
            let expected_probe = expected_urls.is_none_or(|urls| urls.contains(&row.pr_url));
            match probes.get(&row.pr_url) {
                None if expected_probe => diagnostics::held(self.db, &row, None, &row.head, "probe_absent", &()),
                Some(Err(error)) => diagnostics::held(self.db, &row, None, &row.head, "probe_failed", error),
                _ => {}
            }
            let probe = probes.get(&row.pr_url).and_then(|probe| probe.as_ref().ok());
            if let Err(error) = self.advance_continuation(&row, probe, now, &mut report).await {
                tracing::warn!(pr_url = %row.pr_url, ?error, "could not advance CI continuation");
            }
        }
        report
    }

    async fn advance_continuation(
        &self,
        row: &CiContinuation,
        probe: Option<&PrLifecycleProbe>,
        now: i64,
        report: &mut ContinuationReport,
    ) -> Result<()> {
        let mut passed_undelivered: Option<&str> = None;
        if let Some(probe) = probe
            && let PrLifecycleState::Open(open) = &probe.state
            && let Some(head) = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty())
        {
            let conflicted = open.mergeability == OpenPrMergeability::Conflict;
            let mut evaluation = diagnostics::Evaluation {
                db: self.db,
                row,
                probe,
                head,
                finished: false,
            };
            let verdict = self.head_verdict(probe, head, conflicted).await;
            evaluation.finished = true;
            let observed = match verdict.verdict {
                RequiredChecks::NoneRequired | RequiredChecks::Passed if !conflicted => {
                    match self.db.satisfy_ci_continuation_with_reason(&row.pr_url, head)? {
                        Ok(released) => {
                            self.clear_stall(row, report);
                            report.changed(row);
                            if released.review_pending {
                                report.review_due.push(released);
                            }
                            return Ok(());
                        }
                        Err(blocker) => {
                            diagnostics::held(self.db, row, Some(probe), head, &format!("{blocker:?}"), &verdict)
                        }
                    }
                    if head != row.accepted_head {
                        passed_undelivered = Some(head);
                    }
                    Some(CiContinuationState::Waiting)
                }
                RequiredChecks::Failed => Some(CiContinuationState::Failed),
                RequiredChecks::Pending => Some(CiContinuationState::Waiting),
                // Nothing was learned about an unchanged head.
                _ => (head != row.head).then_some(CiContinuationState::Waiting),
            };
            if !matches!(verdict.verdict, RequiredChecks::NoneRequired | RequiredChecks::Passed) || conflicted {
                diagnostics::held(
                    self.db,
                    row,
                    Some(probe),
                    head,
                    &if conflicted {
                        "merge_conflict".to_owned()
                    } else {
                        format!("{}:{:?}", verdict.reason, verdict.verdict)
                    },
                    &verdict,
                );
            }
            if let Some(state) = observed
                && self.db.observe_ci_continuation(&row.pr_url, head, state)?
            {
                self.clear_stall(row, report);
                report.changed(row);
                return Ok(());
            }
        } else if let Some(probe) = probe {
            diagnostics::held(
                self.db,
                row,
                Some(probe),
                &row.head,
                "probe_not_open_or_missing_head",
                &(),
            );
        }
        if row.state != CiContinuationState::Satisfied
            && now.saturating_sub(row.state_changed_at) >= CI_STALL_SECS
            && self.db.is_ci_continuation_idle(&row.pr_url)?
        {
            self.report_stall(row, passed_undelivered, report)?;
        } else {
            self.clear_stall(row, report);
        }
        Ok(())
    }

    /// What `head` shows. The base branch's rules are read only when the
    /// observation alone cannot settle it.
    async fn head_verdict(&self, probe: &PrLifecycleProbe, head: &str, conflicted: bool) -> HeadVerdict {
        let listed = required_checks(probe.ci_checks.as_ref(), &RequiredContexts::Unknown);
        if conflicted || listed != RequiredChecks::Unknown {
            return HeadVerdict::new(listed, "listed_required_checks_unsettled");
        }
        let Some(node_id) = probe.node_id.as_deref() else {
            return HeadVerdict::new(RequiredChecks::Unknown, "node_id_missing");
        };
        match tokio::time::timeout(TARGET_READ_TIMEOUT, publication_target(self.github, node_id)).await {
            Ok(Ok(target)) => {
                let verdict = if target.head == head {
                    required_checks(probe.ci_checks.as_ref(), &target.required)
                } else {
                    RequiredChecks::Unknown
                };
                let reason = if target.head != head {
                    "target_head_changed"
                } else {
                    match probe.ci_checks.as_ref().map(|c| &c.completeness) {
                        None => "checks_missing",
                        Some(CiCompleteness::Incomplete { .. }) => "checks_incomplete",
                        _ => "required_checks_verdict",
                    }
                };
                HeadVerdict {
                    verdict,
                    reason,
                    required: Some(target.required),
                    target_head: Some(target.head),
                    error: None,
                }
            }
            Ok(Err(error)) => {
                let mut verdict = HeadVerdict::new(RequiredChecks::Unknown, "required_checks_read_failed");
                verdict.error = Some(error.to_string());
                verdict
            }
            Err(_) => HeadVerdict::new(RequiredChecks::Unknown, "required_checks_read_timed_out"),
        }
    }

    fn report_stall(
        &self,
        row: &CiContinuation,
        passed_undelivered: Option<&str>,
        report: &mut ContinuationReport,
    ) -> Result<()> {
        if self.has_stall(row)? {
            return Ok(());
        }
        let body = if let Some(head) = passed_undelivered {
            format!(
                "{}: required checks passed on a newer head ({head}) that was never delivered by a run. \
                 Review the pull request on GitHub and move the card forward manually if this head is ready.",
                row.pr_url
            )
        } else {
            let what = if row.state == CiContinuationState::Failed {
                "required checks failed and no run is working on a fix"
            } else {
                "required checks have not passed and may never have started"
            };
            format!(
                "{}: {what}. Check the pull request's checks on GitHub and rerun them if needed.",
                row.pr_url
            )
        };
        self.db.upsert_refreshing_work_item_attention(
            &row.work_item_id,
            PR_CI_CONTINUATION_STALLED,
            "CI has not finished",
            &body,
        )?;
        report.changed(row);
        Ok(())
    }

    fn has_stall(&self, row: &CiContinuation) -> Result<bool> {
        Ok(self
            .db
            .list_attention_items_for_work_item(&row.work_item_id)?
            .iter()
            .any(|item| item.kind == PR_CI_CONTINUATION_STALLED && item.status == "open"))
    }

    fn clear_stall(&self, row: &CiContinuation, report: &mut ContinuationReport) {
        match self
            .db
            .resolve_work_item_attention_kind(&row.work_item_id, PR_CI_CONTINUATION_STALLED)
        {
            Ok(0) => {}
            Ok(_) => report.changed(row),
            Err(error) => tracing::warn!(?error, "could not clear a CI stall attention item"),
        }
    }
}
