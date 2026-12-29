//! One publication pass over every PR the engine is watching, against
//! observations a caller already holds.
//!
//! The pass accepts delivery from execution history, so it needs no hand-off
//! from the run that did the work and picks up after an engine restart. It
//! also says, on the work item, when a draft has been left with nothing that
//! will publish it.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use boss_engine_storage_values::attention_kinds::PR_DRAFT_UNPUBLISHED;
use boss_observation_contracts::{PrLifecycleProbe, PrLifecycleState};
use boss_work_db::{DraftProducers, DraftWatch};

use crate::{
    CHECKS_FAILED, CHECKS_UNPROVEN, DraftBlocker, DraftPrPublisher, PublicationOutcome, UNIDENTIFIED, blocker_reason,
};

/// What a pass changed, for the caller to announce.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    /// PRs seen published for the first time.
    pub published: Vec<String>,
    /// `(product_id, work_item_id)` of items whose attention items changed.
    pub changed_items: Vec<(String, String)>,
}

impl DraftPrPublisher<'_> {
    /// Publish every watched draft whose conditions now hold.
    ///
    /// `watches` must have been read before `probes` were requested; a watched
    /// PR with no successful observation is left for a later pass.
    /// `declarations_required` is false only when runs are not asked to
    /// declare delivery.
    pub async fn publish_ready(
        &self,
        watches: &[DraftWatch],
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        declarations_required: bool,
        now: i64,
    ) -> PassReport {
        self.publish_ready_for(watches, probes, None, declarations_required, now)
            .await
    }

    /// Publish every watched draft whose conditions now hold. When
    /// `expected_urls` is `Some`, a missing probe is logged only for non-manual
    /// watches in that set so targeted passes do not log false omissions.
    pub async fn publish_ready_for(
        &self,
        watches: &[DraftWatch],
        probes: &HashMap<String, Result<PrLifecycleProbe, String>>,
        expected_urls: Option<&HashSet<String>>,
        declarations_required: bool,
        now: i64,
    ) -> PassReport {
        let mut report = PassReport::default();
        for watch in watches {
            let probe = match probes.get(&watch.pr_url) {
                Some(Ok(probe)) => probe,
                Some(Err(error)) => {
                    tracing::warn!(
                        pr_url = %watch.pr_url,
                        work_item_id = %watch.work_item_id,
                        manual = watch.manual,
                        owned = watch.owned,
                        %error,
                        "draft publication skipped: probe failed",
                    );
                    continue;
                }
                None => {
                    if !watch.manual && expected_urls.is_none_or(|urls| urls.contains(&watch.pr_url)) {
                        tracing::warn!(
                            pr_url = %watch.pr_url,
                            work_item_id = %watch.work_item_id,
                            owned = watch.owned,
                            "draft publication skipped: probe absent",
                        );
                    }
                    continue;
                }
            };
            if let Err(error) = self
                .advance(watch, probe, declarations_required, now, &mut report)
                .await
            {
                tracing::warn!(pr_url = %watch.pr_url, ?error, "could not advance draft publication");
            }
        }
        match self
            .db
            .resolve_unwatched_draft_attentions(PR_DRAFT_UNPUBLISHED, watches)
        {
            Ok(changed) => report.changed_items.extend(changed),
            Err(error) => tracing::warn!(?error, "could not clear finished draft attention items"),
        }
        report
    }

    async fn advance(
        &self,
        watch: &DraftWatch,
        probe: &PrLifecycleProbe,
        declarations_required: bool,
        now: i64,
        report: &mut PassReport,
    ) -> Result<()> {
        let url = watch.pr_url.as_str();
        let open = matches!(probe.state, PrLifecycleState::Open(_));
        if !watch.owned {
            match probe.is_draft {
                // The run that opened it never reported it. When the branch
                // gate is enabled, adopt only when the PR head branch matches
                // the intent's expected branch or any primary execution branch
                // of the work item. Leave the intent untouched when GitHub did
                // not report a head branch.
                Some(true) if open => {
                    if self.adopt_branch_gate
                        && let Some(expected) = watch.expected_branch.as_deref().filter(|s| !s.is_empty())
                    {
                        let mut branches = self.db.primary_execution_branches(&watch.work_item_id)?;
                        if !branches.iter().any(|b| b == expected) {
                            branches.push(expected.to_owned());
                        }
                        let Some(head_ref) = probe.head_ref_name.as_deref().filter(|s| !s.is_empty()) else {
                            return Ok(());
                        };
                        if !boss_engine_storage_values::branch_identity::head_identifies_any_branch(head_ref, &branches)
                        {
                            self.db.clear_draft_pr_intent(&watch.work_item_id)?;
                            return Ok(());
                        }
                    }
                    self.db
                        .record_draft_pr_adopted(url, &watch.work_item_id, watch.manual)?;
                    self.db.clear_draft_pr_intent(&watch.work_item_id)?;
                }
                Some(false) => return self.db.clear_draft_pr_intent(&watch.work_item_id),
                _ => return Ok(()),
            }
        }
        let producers = self
            .db
            .draft_pr_producers(url, &watch.work_item_id, declarations_required)?;
        let head = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty());
        // Only the head the run itself delivered is accepted; one that arrived
        // any other way is compared against it, never adopted.
        if let (Some(head), Some(execution)) = (head, producers.delivered_by.as_deref())
            && producers.delivered_head.as_deref() == Some(head)
            && open
            && !watch.manual
            && probe.is_draft == Some(true)
        {
            self.db.accept_draft_pr_delivery(url, head, Some(execution))?;
        }
        let previous = self.db.draft_publication(url)?.and_then(|row| row.reason);
        let outcome = self
            .reconcile_for(probe, watch.head_generation, declarations_required, now)
            .await?;
        if let PublicationOutcome::Waiting(reason)
        | PublicationOutcome::RetryLater(reason)
        | PublicationOutcome::Stopped(reason) = &outcome
            && previous.as_deref() != Some(reason.as_str())
        {
            tracing::info!(pr_url = url, ?head, reason, ?producers,
                work_item_id = %watch.work_item_id, "draft publication waiting reason changed");
        }
        if outcome == PublicationOutcome::Published {
            report.published.push(url.to_owned());
        }
        let stranded = self.stranded_reason(watch, probe, &producers, previous.as_deref(), &outcome)?;
        self.report_stranded(watch, stranded, report)
    }

    /// Why nothing will publish this draft unless something else happens.
    fn stranded_reason(
        &self,
        watch: &DraftWatch,
        probe: &PrLifecycleProbe,
        producers: &DraftProducers,
        previous: Option<&str>,
        outcome: &PublicationOutcome,
    ) -> Result<Option<String>> {
        if watch.manual
            || producers.pending
            || !matches!(probe.state, PrLifecycleState::Open(_))
            || probe.is_draft != Some(true)
        {
            return Ok(None);
        }
        let Some(row) = self.db.draft_publication(&watch.pr_url)? else {
            return Ok(None);
        };
        if row.published_at.is_some() {
            return Ok(None);
        }
        if let PublicationOutcome::Stopped(reason) = outcome {
            return Ok(Some(reason.clone()));
        }
        if producers.delivered_by.is_none()
            && (row.delivered_execution_id.is_some() || row.delivered_head.as_deref() != probe.head_ref_oid.as_deref())
        {
            return Ok(Some(
                "The work stopped before it was declared delivered, and no run is working on it".to_owned(),
            ));
        }
        // The rest may clear by itself, so only a second sighting is reported.
        // For failed checks this also leaves time for the run that fixes them,
        // which is started after this in the pass that first sees the failure.
        let (PublicationOutcome::Waiting(why) | PublicationOutcome::RetryLater(why)) = outcome else {
            return Ok(None);
        };
        if previous != Some(why.as_str()) {
            return Ok(None);
        }
        let undelivered =
            why == blocker_reason(DraftBlocker::NotDelivered) || why == blocker_reason(DraftBlocker::StaleHead);
        let reason = match why.as_str() {
            CHECKS_FAILED => "Required checks failed, and no run is working on a fix",
            CHECKS_UNPROVEN => {
                "GitHub does not show that every required check passed. Mark it ready for review on GitHub once you \
                 are satisfied"
            }
            UNIDENTIFIED => UNIDENTIFIED,
            _ if undelivered && producers.delivered_by.is_some() => {
                "The latest commit was not delivered by a run. Press Merge to accept it and publish"
            }
            _ => return Ok(None),
        };
        Ok(Some(reason.to_owned()))
    }

    fn report_stranded(&self, watch: &DraftWatch, reason: Option<String>, report: &mut PassReport) -> Result<()> {
        let open = self
            .db
            .list_attention_items_for_work_item(&watch.work_item_id)?
            .into_iter()
            .find(|item| item.kind == PR_DRAFT_UNPUBLISHED && item.status == "open");
        match reason {
            Some(reason) => {
                let body = format!("{}: this pull request is still a draft. {reason}.", watch.pr_url);
                if open.is_some_and(|item| item.body_markdown == body) {
                    return Ok(());
                }
                self.db.upsert_refreshing_work_item_attention(
                    &watch.work_item_id,
                    PR_DRAFT_UNPUBLISHED,
                    "Pull request is still a draft",
                    &body,
                )?;
            }
            None if open.is_some() => {
                self.db
                    .resolve_work_item_attention_kind(&watch.work_item_id, PR_DRAFT_UNPUBLISHED)?;
            }
            None => return Ok(()),
        }
        report
            .changed_items
            .push((watch.product_id.clone(), watch.work_item_id.clone()));
        Ok(())
    }
}
