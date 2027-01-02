//! Bring a pull request with an old base up to date before it is queued to merge.
//!
//! A PR whose checks passed against an old `main` can merge cleanly in git and
//! still fail to build in the merge queue, which ejects it and rebuilds every
//! entry behind it. [`FreshnessGate`] is asked just before the engine submits a
//! PR to GitHub's merge queue. When the base is old it starts one rebase for the
//! standing merge request and holds the submission; the request then continues
//! through the ordinary repair continuation once checks pass on the new head.
//!
//! Every doubt resolves towards submitting, which is the behaviour without this
//! gate: a lookup that fails, a rebase that cannot run, or a restart mid-rebase
//! never leaves a request waiting on the gate.

mod github;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_storage_values::merge_mechanism::MergeMechanism;
use boss_protocol::{MergeIntent, WorkItem};
use boss_work_db::{
    MERGE_FRESHNESS_UPDATED_PREFIX, MERGE_FRESHNESS_UPDATING_PREFIX, MergeFreshnessFinish, MergeFreshnessResult,
    MergeFreshnessStart, PendingMergeCheck, WorkDb,
};

pub use github::GitHubBaseAgeLookup;

/// Where a PR head sits relative to its base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseAge {
    /// The base-branch commit the head is built on.
    pub base_sha: String,
    /// Commit time of `base_sha`, in epoch seconds.
    pub base_committed_at: i64,
    /// Commits the base branch has that the head does not.
    pub behind_by: i64,
}

/// The two cheap GitHub reads that date a PR's base.
#[async_trait]
pub trait BaseAgeLookup: Send + Sync {
    async fn head(&self, pr_url: &str) -> Result<PrHead>;
    async fn base_age(&self, pr_url: &str, base_branch: &str, head_sha: &str) -> Result<BaseAge>;
}

/// A PR's head and the branch it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrHead {
    pub head_sha: String,
    pub base_branch: String,
}

/// What the rebase did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Rebased and pushed. `new_head_sha` is `None` when it was not recorded.
    Pushed { new_head_sha: Option<String> },
    /// The rebase conflicted and automatic resolution owns it now.
    Conflicted,
    /// Rebased and pushed, but the new head is held for a person to sign off
    /// deletions of merged work; the request has been paused.
    HaltedForSignoff { new_head_sha: Option<String> },
    /// Nothing was pushed, for the given reason.
    NotUpdated(String),
}

/// What the gate needs from the engine around it.
#[async_trait]
pub trait QueueHost: Send + Sync {
    /// Whether `head` could be submitted to GitHub's merge queue right now and
    /// may be rebased: the base branch has a queue, the PR is open and not
    /// already in it, its required checks passed, and automatic maintenance is
    /// not switched off for it. This reads the whole PR, so it is only asked
    /// about a head whose base is already known to be old.
    async fn is_queueable(&self, candidate: &PendingMergeCheck, head: &PrHead) -> bool;
    /// The head of a PR that the queue would take once its pending required
    /// checks pass, and that [`Self::is_queueable`] would accept then.
    async fn head_awaiting_checks(&self, candidate: &PendingMergeCheck) -> Option<String>;
    /// Rebase `head_sha` onto the latest base with the engine's mechanical
    /// rebase.
    async fn update(&self, candidate: &PendingMergeCheck, head_sha: &str) -> UpdateOutcome;
    /// The card changed.
    async fn card_changed(&self, candidate: &PendingMergeCheck);
    /// Look at the PR again soon.
    async fn reconcile(&self, pr_url: &str);
}

/// Live configuration, read on every submission.
pub trait FreshnessPolicy: Send + Sync {
    fn enabled(&self) -> bool;
    fn max_base_age_secs(&self) -> i64;
    /// Whether an accepted merge-queue repair is queued as it is, however old
    /// its base.
    fn keeps_accepted_repair_heads(&self) -> bool;
}

/// A head whose base is old enough to update.
struct StaleBase {
    head: PrHead,
    age: BaseAge,
}

#[derive(Clone, bon::Builder)]
pub struct FreshnessGate {
    work_db: Arc<WorkDb>,
    host: Arc<dyn QueueHost>,
    lookup: Arc<dyn BaseAgeLookup>,
    policy: Arc<dyn FreshnessPolicy>,
}

impl FreshnessGate {
    /// For a Merge click: the head to hold as a waiting request instead of
    /// submitting it now, because it has to be brought up to date first. Writes
    /// nothing; [`Self::hold_before_submit`] starts the update once the request
    /// is recorded.
    pub async fn defers(&self, work_item_id: &str, pr_url: &str) -> Option<String> {
        if !self.policy.enabled() {
            return None;
        }
        match self.work_db.running_merge_freshness_update_head(work_item_id, pr_url) {
            Ok(Some(head)) => Some(head),
            Ok(None) => {
                let candidate = self.candidate(work_item_id, pr_url)?;
                // Arming auto-merge now would let GitHub queue the head once
                // checks pass, without the base ever being looked at.
                if let Some(head) = self.host.head_awaiting_checks(&candidate).await {
                    return Some(head);
                }
                self.stale_base(&candidate).await.map(|stale| stale.head.head_sha)
            }
            Err(err) => {
                tracing::warn!(
                    work_item_id,
                    pr_url,
                    ?err,
                    "merge freshness: could not read update records"
                );
                None
            }
        }
    }

    /// Asked just before a standing request's `head_sha` is submitted. `true`
    /// means do not submit it now.
    pub async fn hold_before_submit(&self, candidate: &PendingMergeCheck, head_sha: &str) -> bool {
        if !self.policy.enabled() {
            return false;
        }
        self.try_hold(candidate, head_sha).await.unwrap_or_else(|err| {
            tracing::warn!(
                work_item_id = %candidate.work_item_id,
                pr_url = %candidate.pr_url,
                ?err,
                "merge freshness: could not check the base; submitting as before",
            );
            false
        })
    }

    async fn try_hold(&self, candidate: &PendingMergeCheck, head_sha: &str) -> Result<bool> {
        let (work_item_id, pr_url) = (candidate.work_item_id.as_str(), candidate.pr_url.as_str());
        // Only a person's approval is kept waiting; engine-initiated merges are
        // submitted as they are.
        if self
            .work_db
            .active_merge_intent_is_requested_by_person(work_item_id, pr_url)?
            != Some(true)
        {
            return Ok(false);
        }
        let Some(intent) = self.work_db.active_merge_intent(work_item_id, pr_url)? else {
            return Ok(false);
        };
        if let Some(record) = self.work_db.merge_freshness_update(&intent.id)? {
            // One update per request. A probe older than the push still shows
            // the head the update replaced.
            return Ok(match record.result {
                MergeFreshnessResult::Updating => true,
                MergeFreshnessResult::Updated => record.old_head_sha == head_sha,
                _ => false,
            });
        }
        if self
            .work_db
            .running_merge_freshness_update_head(work_item_id, pr_url)?
            .is_some()
        {
            // A newer request arrived while an earlier one's update runs.
            let card = format!("{MERGE_FRESHNESS_UPDATING_PREFIX}base before queueing");
            self.work_db.set_merge_freshness_card(work_item_id, pr_url, &card)?;
            self.host.card_changed(candidate).await;
            return Ok(true);
        }
        let stale = match self.candidate(work_item_id, pr_url) {
            Some(eligible) => self.stale_base(&eligible).await,
            None => None,
        };
        // The lookups took time; never submit for a request that ended meanwhile.
        if self
            .work_db
            .active_merge_intent(work_item_id, pr_url)?
            .is_none_or(|current| current.id != intent.id)
        {
            return Ok(true);
        }
        match stale {
            Some(stale) if stale.head.head_sha == head_sha => self.start(candidate, &intent, stale).await,
            _ => Ok(false),
        }
    }

    /// `Some` for a PR whose base is looked at before queueing: it merges
    /// through GitHub's native merge queue and is not urgent.
    fn candidate(&self, work_item_id: &str, pr_url: &str) -> Option<PendingMergeCheck> {
        let product_id = match self.work_db.get_work_item(work_item_id) {
            Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => {
                // Urgent merges go straight to the queue.
                if boss_work_db::is_critical(&task.priority) {
                    return None;
                }
                task.product_id
            }
            _ => return None,
        };
        let product = self.work_db.get_product(&product_id).ok().flatten()?;
        if !matches!(
            MergeMechanism::parse(product.merge_mechanism.as_deref()),
            Ok(MergeMechanism::Direct)
        ) {
            return None;
        }
        Some(PendingMergeCheck {
            work_item_id: work_item_id.to_owned(),
            product_id,
            pr_url: pr_url.to_owned(),
        })
    }

    /// `Some` when the queue would take this PR now and its base is older than
    /// the threshold while the base branch has moved on.
    async fn stale_base(&self, candidate: &PendingMergeCheck) -> Option<StaleBase> {
        let (work_item_id, pr_url) = (candidate.work_item_id.as_str(), candidate.pr_url.as_str());
        let (head, age) = match self.date_base(pr_url).await {
            Ok(dated) => dated,
            Err(err) => {
                tracing::warn!(
                    work_item_id,
                    pr_url,
                    ?err,
                    "merge freshness: could not read the base age"
                );
                return None;
            }
        };
        let age_secs = boss_engine_utils::epoch_time::now_epoch_secs() - age.base_committed_at;
        if age.behind_by == 0 || age_secs <= self.policy.max_base_age_secs() {
            return None;
        }
        if self.is_kept_repair_head(candidate, &head.head_sha) {
            return None;
        }
        self.host
            .is_queueable(candidate, &head)
            .await
            .then_some(StaleBase { head, age })
    }

    fn is_kept_repair_head(&self, candidate: &PendingMergeCheck, head_sha: &str) -> bool {
        let (work_item_id, pr_url) = (candidate.work_item_id.as_str(), candidate.pr_url.as_str());
        self.policy.keeps_accepted_repair_heads()
            && self
                .work_db
                .is_accepted_queue_repair_head(work_item_id, pr_url, head_sha)
                .unwrap_or_else(|err| {
                    tracing::warn!(
                        work_item_id,
                        pr_url,
                        ?err,
                        "merge freshness: could not read repair records"
                    );
                    false
                })
    }

    async fn date_base(&self, pr_url: &str) -> Result<(PrHead, BaseAge)> {
        let head = self.lookup.head(pr_url).await?;
        let age = self.lookup.base_age(pr_url, &head.base_branch, &head.head_sha).await?;
        Ok((head, age))
    }

    async fn start(&self, candidate: &PendingMergeCheck, intent: &MergeIntent, stale: StaleBase) -> Result<bool> {
        let age_secs = boss_engine_utils::epoch_time::now_epoch_secs() - stale.age.base_committed_at;
        let was = format!("(base was {} old)", hours_phrase(age_secs));
        let base = &stale.head.base_branch;
        let start = MergeFreshnessStart::builder()
            .merge_intent_id(&intent.id)
            .work_item_id(&candidate.work_item_id)
            .pr_url(&candidate.pr_url)
            .base_branch(base)
            .old_head_sha(&stale.head.head_sha)
            .old_base_sha(&stale.age.base_sha)
            .old_base_committed_at(stale.age.base_committed_at)
            .behind_by(stale.age.behind_by)
            .card_detail(format!("{MERGE_FRESHNESS_UPDATING_PREFIX}{base} before queueing {was}"))
            .build();
        if !self.work_db.begin_merge_freshness_update(&start)? {
            // Another pass claimed this request's update first.
            return Ok(true);
        }
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            old_head_sha = %start.old_head_sha,
            old_base_sha = %start.old_base_sha,
            base_age_secs = age_secs,
            behind_by = start.behind_by,
            "merge freshness: updating the PR before queueing it",
        );
        self.host.card_changed(candidate).await;
        let updated_card = format!("{MERGE_FRESHNESS_UPDATED_PREFIX}{base} before queueing {was}; waiting for checks");
        let gate = self.clone();
        let candidate = candidate.clone();
        let intent_id = intent.id.clone();
        tokio::spawn(async move {
            gate.run_update(candidate, intent_id, stale, updated_card).await;
        });
        Ok(true)
    }

    /// The base commit the pushed head sits on.
    async fn base_sha_of(
        &self,
        candidate: &PendingMergeCheck,
        stale: &StaleBase,
        head: Option<&str>,
    ) -> Option<String> {
        self.lookup
            .base_age(&candidate.pr_url, &stale.head.base_branch, head?)
            .await
            .ok()
            .map(|age| age.base_sha)
    }

    async fn run_update(
        &self,
        candidate: PendingMergeCheck,
        intent_id: String,
        stale: StaleBase,
        updated_card: String,
    ) {
        let host = self.host.clone();
        let job_candidate = candidate.clone();
        let head_sha = stale.head.head_sha.clone();
        // Its own task so that a panic still closes the record.
        let outcome = tokio::spawn(async move { host.update(&job_candidate, &head_sha).await })
            .await
            .unwrap_or_else(|err| UpdateOutcome::NotUpdated(err.to_string()));
        let conflicted = outcome == UpdateOutcome::Conflicted;
        let finish = match outcome {
            UpdateOutcome::Pushed { new_head_sha } => {
                let new_base_sha = self.base_sha_of(&candidate, &stale, new_head_sha.as_deref()).await;
                MergeFreshnessFinish {
                    result: MergeFreshnessResult::Updated,
                    new_head_sha,
                    new_base_sha,
                    card_detail: Some(updated_card),
                }
            }
            UpdateOutcome::HaltedForSignoff { new_head_sha } => MergeFreshnessFinish {
                result: MergeFreshnessResult::HaltedForSignoff,
                new_base_sha: self.base_sha_of(&candidate, &stale, new_head_sha.as_deref()).await,
                new_head_sha,
                // The halt already ended the request with its own card text.
                card_detail: None,
            },
            UpdateOutcome::Conflicted => MergeFreshnessFinish {
                result: MergeFreshnessResult::Conflict,
                new_head_sha: None,
                new_base_sha: None,
                card_detail: None,
            },
            UpdateOutcome::NotUpdated(reason) => {
                tracing::warn!(
                    work_item_id = %candidate.work_item_id,
                    pr_url = %candidate.pr_url,
                    reason,
                    "merge freshness: the PR was not updated; it will be queued as it is",
                );
                MergeFreshnessFinish {
                    result: MergeFreshnessResult::Failed,
                    new_head_sha: None,
                    new_base_sha: None,
                    card_detail: None,
                }
            }
        };
        tracing::info!(
            work_item_id = %candidate.work_item_id,
            pr_url = %candidate.pr_url,
            old_base_sha = %stale.age.base_sha,
            new_base_sha = finish.new_base_sha.as_deref().unwrap_or(""),
            result = finish.result.as_str(),
            "merge freshness: update finished",
        );
        if let Err(err) = self.work_db.finish_merge_freshness_update(&intent_id, &finish) {
            tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "merge freshness: could not record the result");
        }
        if conflicted && let Err(err) = self.work_db.hold_merge_intent_for_repair(&intent_id) {
            tracing::warn!(work_item_id = %candidate.work_item_id, ?err, "merge freshness: could not hold the request");
        }
        self.host.reconcile(&candidate.pr_url).await;
        self.host.card_changed(&candidate).await;
    }
}

fn hours_phrase(age_secs: i64) -> String {
    match age_secs / 3600 {
        0 => "less than an hour".to_owned(),
        1 => "1 hour".to_owned(),
        hours => format!("{hours} hours"),
    }
}
