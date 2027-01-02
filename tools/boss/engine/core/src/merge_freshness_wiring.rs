//! Put [`boss_engine_merge_freshness::FreshnessGate`] in front of the engine's
//! GitHub merge submissions.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_merge_freshness::{
    FreshnessGate, FreshnessPolicy, GitHubBaseAgeLookup, PrHead, QueueHost, UpdateOutcome,
};
use boss_execution_contracts::{CubeClient, ExecutionPublisher};
use boss_observation_contracts::{
    MergeProbe, OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};

use crate::conflict_ladder::WorkspaceRefusal;
use crate::conflict_watch::{CiMergeRebaseOutcome, MergeRebaseTerms, auto_pr_maintenance_disabled, rebase_for_merge};
use crate::feature_flags::{FeatureFlagsStore, MERGE_BASE_FRESHNESS_UPDATE_FLAG};
use crate::merge_when_ready::{DirectMergeExecutor, DirectMergeSuccess};
use crate::settings::{MERGE_FRESHNESS_MAX_BASE_AGE_HOURS_SETTING, SettingsStore};
use crate::work::{GhPrStateChecker, PendingMergeCheck, WorkDb};

/// Used when the setting cannot be read.
const DEFAULT_MAX_BASE_AGE_HOURS: i64 = 6;

#[derive(bon::Builder)]
pub struct MergeFreshnessWiring {
    work_db: Arc<WorkDb>,
    publisher: Arc<dyn ExecutionPublisher>,
    cube_client: Arc<dyn CubeClient>,
    probe: Arc<dyn MergeProbe>,
    feature_flags: Arc<FeatureFlagsStore>,
    settings: Arc<SettingsStore>,
}

/// `inner`, with standing merge requests whose base is old held until the PR has
/// been brought up to date.
pub fn gate_merge_submissions(
    inner: Arc<dyn DirectMergeExecutor>,
    wiring: MergeFreshnessWiring,
) -> Arc<dyn DirectMergeExecutor> {
    let host = EngineHost {
        work_db: wiring.work_db.clone(),
        publisher: wiring.publisher,
        cube_client: wiring.cube_client,
        probe: wiring.probe,
        feature_flags: wiring.feature_flags.clone(),
    };
    let gate = FreshnessGate::builder()
        .work_db(wiring.work_db)
        .host(Arc::new(host))
        .lookup(Arc::new(GitHubBaseAgeLookup))
        .policy(Arc::new(LivePolicy {
            feature_flags: wiring.feature_flags,
            settings: wiring.settings,
        }))
        .build();
    with_gate(inner, gate)
}

pub(crate) fn with_gate(inner: Arc<dyn DirectMergeExecutor>, gate: FreshnessGate) -> Arc<dyn DirectMergeExecutor> {
    Arc::new(GatedExecutor { inner, gate })
}

struct GatedExecutor {
    inner: Arc<dyn DirectMergeExecutor>,
    gate: FreshnessGate,
}

#[async_trait]
impl DirectMergeExecutor for GatedExecutor {
    async fn execute(&self, pr_url: &str) -> Result<DirectMergeSuccess> {
        self.inner.execute(pr_url).await
    }

    async fn execute_matching_head(&self, pr_url: &str, expected_head_sha: Option<&str>) -> Result<DirectMergeSuccess> {
        self.inner.execute_matching_head(pr_url, expected_head_sha).await
    }

    async fn disarm(&self, pr_url: &str) -> Result<()> {
        self.inner.disarm(pr_url).await
    }

    async fn auto_merge_enabled(&self, pr_url: &str) -> Result<bool> {
        self.inner.auto_merge_enabled(pr_url).await
    }

    async fn hold_before_submit(&self, candidate: &PendingMergeCheck, head_sha: &str) -> bool {
        self.gate.hold_before_submit(candidate, head_sha).await
    }

    async fn defers_for_base_update(&self, work_item_id: &str, pr_url: &str) -> Option<String> {
        self.gate.defers(work_item_id, pr_url).await
    }
}

struct LivePolicy {
    feature_flags: Arc<FeatureFlagsStore>,
    settings: Arc<SettingsStore>,
}

impl FreshnessPolicy for LivePolicy {
    fn enabled(&self) -> bool {
        self.feature_flags.is_enabled(MERGE_BASE_FRESHNESS_UPDATE_FLAG)
    }

    fn max_base_age_secs(&self) -> i64 {
        self.settings
            .get_int(MERGE_FRESHNESS_MAX_BASE_AGE_HOURS_SETTING)
            .unwrap_or(DEFAULT_MAX_BASE_AGE_HOURS)
            * 3600
    }

    fn keeps_accepted_repair_heads(&self) -> bool {
        self.feature_flags
            .is_enabled(&boss_work_db::flags::QUEUE_REPAIR_ACCEPTS_ADVANCED_MAIN)
    }
}

pub(crate) struct EngineHost {
    pub(crate) work_db: Arc<WorkDb>,
    pub(crate) publisher: Arc<dyn ExecutionPublisher>,
    pub(crate) cube_client: Arc<dyn CubeClient>,
    pub(crate) probe: Arc<dyn MergeProbe>,
    pub(crate) feature_flags: Arc<FeatureFlagsStore>,
}

impl EngineHost {
    async fn probe_pr(&self, pr_url: &str) -> Option<PrLifecycleProbe> {
        self.probe
            .probe(pr_url)
            .await
            .inspect_err(|err| tracing::warn!(pr_url, ?err, "merge freshness: could not read the PR"))
            .ok()
    }
}

#[async_trait]
impl QueueHost for EngineHost {
    async fn is_queueable(&self, candidate: &PendingMergeCheck, head: &PrHead) -> bool {
        let Some(probe) = self.probe_pr(&candidate.pr_url).await else {
            return false;
        };
        queueable_head(&probe).as_ref() == Some(head)
            && !auto_pr_maintenance_disabled(&self.work_db, candidate, &probe.labels)
    }

    async fn head_awaiting_checks(&self, candidate: &PendingMergeCheck) -> Option<String> {
        let probe = self.probe_pr(&candidate.pr_url).await?;
        let head = head_queued_once_checks_are(&probe, OpenPrCiStatus::InFlight)?;
        (!auto_pr_maintenance_disabled(&self.work_db, candidate, &probe.labels)).then_some(head.head_sha)
    }

    async fn update(&self, candidate: &PendingMergeCheck, head_sha: &str) -> UpdateOutcome {
        let Some(probe) = self.probe_pr(&candidate.pr_url).await else {
            return UpdateOutcome::NotUpdated("could not read the PR".into());
        };
        if probe.head_ref_oid.as_deref() != Some(head_sha) {
            return UpdateOutcome::NotUpdated("the PR head changed".into());
        }
        let (outcome, attempt_id) = rebase_for_merge(
            &self.work_db,
            self.publisher.as_ref(),
            self.cube_client.as_ref(),
            &GhPrStateChecker,
            candidate,
            &probe,
            MergeRebaseTerms {
                blocked_reason: "ci_failure",
                feature_flags: Some(self.feature_flags.as_ref()),
                // The update is optional: a workspace that cannot be
                // prepared must leave the card as it is.
                refusal: WorkspaceRefusal::DropAttempt,
                carry_policy: crate::conflict_ladder::DraftCarryForwardPolicy::from_feature_flags(Some(
                    &self.feature_flags,
                )),
            },
        )
        .await;
        // Read the attempt this rebase ran: rung 0 reclassifies it, so it
        // cannot be looked up by event source.
        let pushed_head = || {
            let id = attempt_id.as_deref()?;
            self.work_db.get_conflict_resolution(id).ok().flatten()?.head_sha_after
        };
        match outcome {
            CiMergeRebaseOutcome::RebasedAndPushed => UpdateOutcome::Pushed {
                new_head_sha: pushed_head(),
            },
            CiMergeRebaseOutcome::HaltedForSignoff => UpdateOutcome::HaltedForSignoff {
                new_head_sha: pushed_head(),
            },
            CiMergeRebaseOutcome::HandedOffToConflictLadder { .. }
            | CiMergeRebaseOutcome::LockfileRegenerationFailed => UpdateOutcome::Conflicted,
            CiMergeRebaseOutcome::Failed(reason) | CiMergeRebaseOutcome::Busy(reason) => {
                UpdateOutcome::NotUpdated(reason)
            }
            CiMergeRebaseOutcome::DeferredForLiveWriter => {
                UpdateOutcome::NotUpdated("a worker is writing to the PR".into())
            }
            CiMergeRebaseOutcome::MechanicalRungsUnavailable => {
                UpdateOutcome::NotUpdated("no workspace was available".into())
            }
            CiMergeRebaseOutcome::WorkspacePreparationFailed => {
                UpdateOutcome::NotUpdated("the workspace could not be prepared".into())
            }
        }
    }

    async fn card_changed(&self, candidate: &PendingMergeCheck) {
        self.publisher
            .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "merge_freshness_update")
            .await;
    }

    async fn reconcile(&self, pr_url: &str) {
        self.publisher.request_pr_reconcile(pr_url).await;
    }
}

/// The head of `probe`, if it is one GitHub's merge queue would take now.
fn queueable_head(probe: &PrLifecycleProbe) -> Option<PrHead> {
    head_queued_once_checks_are(probe, OpenPrCiStatus::Clean)
}

/// The head of `probe`, if its required checks are `checks` and nothing other
/// than them keeps it out of GitHub's merge queue.
fn head_queued_once_checks_are(probe: &PrLifecycleProbe, checks: OpenPrCiStatus) -> Option<PrHead> {
    if probe.in_merge_queue || probe.github_merge_queue_available != Some(true) {
        return None;
    }
    let PrLifecycleState::Open(open) = &probe.state else {
        return None;
    };
    if open.mergeability != OpenPrMergeability::Clean || open.ci != checks {
        return None;
    }
    if matches!(
        probe.review,
        PrReviewState::Required | PrReviewState::ChangesRequested { .. }
    ) {
        return None;
    }
    if ["DRAFT", "BEHIND"]
        .iter()
        .any(|refused| probe.raw_merge_state_status.eq_ignore_ascii_case(refused))
    {
        return None;
    }
    Some(PrHead {
        head_sha: probe.head_ref_oid.clone().filter(|head| !head.is_empty())?,
        base_branch: probe.base_ref_name.clone().filter(|base| !base.is_empty())?,
    })
}

#[cfg(test)]
mod tests {
    use boss_observation_contracts::OpenPrStatus;

    use super::*;

    fn ready_probe() -> PrLifecycleProbe {
        let mut probe = PrLifecycleProbe::builder()
            .url("https://github.com/o/r/pull/1")
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build();
        probe.github_merge_queue_available = Some(true);
        probe.head_ref_oid = Some("head".into());
        probe.base_ref_name = Some("main".into());
        probe
    }

    fn changed(change: impl FnOnce(&mut PrLifecycleProbe)) -> Option<PrHead> {
        let mut probe = ready_probe();
        change(&mut probe);
        queueable_head(&probe)
    }

    #[test]
    fn a_passing_pr_on_a_queue_branch_is_queueable() {
        assert_eq!(
            queueable_head(&ready_probe()),
            Some(PrHead {
                head_sha: "head".into(),
                base_branch: "main".into(),
            })
        );
    }

    #[test]
    fn anything_the_queue_would_not_take_now_is_not() {
        assert_eq!(changed(|p| p.github_merge_queue_available = Some(false)), None);
        assert_eq!(changed(|p| p.github_merge_queue_available = None), None);
        assert_eq!(changed(|p| p.in_merge_queue = true), None);
        assert_eq!(changed(|p| p.review = PrReviewState::Required), None);
        assert_eq!(changed(|p| p.raw_merge_state_status = "DRAFT".into()), None);
        assert_eq!(changed(|p| p.head_ref_oid = None), None);
        assert_eq!(
            changed(|p| {
                p.state = PrLifecycleState::Open(OpenPrStatus {
                    mergeability: OpenPrMergeability::Conflict,
                    ci: OpenPrCiStatus::Clean,
                })
            }),
            None
        );
        assert_eq!(
            changed(|p| {
                p.state = PrLifecycleState::Open(OpenPrStatus {
                    mergeability: OpenPrMergeability::Clean,
                    ci: OpenPrCiStatus::InFlight,
                })
            }),
            None
        );
    }
}
