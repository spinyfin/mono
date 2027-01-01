//! Deterministic fail-open promoter for `gatekeeper_events`, plus the paced
//! follow-up backlog enqueuer.
//!
//! Runs on [`crate::sweep_loop::spawn_sweep_loop`] every 15 seconds and once on
//! engine boot (crash recovery). Any active `gatekeeper_events` row that
//! outlives its deadline — or any active event when `background_coordinator`
//! is disabled or the background coordinator is unavailable — is atomically
//! promoted to `passthrough` so no worker question is ever dropped or
//! stranded.
//!
//! # Deadlines
//!
//! Two bounds exist, and which instant they count from depends on the
//! `gatekeeper_pickup_deadlines` flag:
//!
//! * **Flag off (default).** `queued_deadline_secs` (180 s) bounds a queued,
//!   never-evaluated event from enqueue; `evaluation_deadline_secs` (300 s)
//!   bounds an evaluating or requeued event from enqueue.
//! * **Flag on.** `queue_bound_secs` (900 s) bounds a queued event from
//!   enqueue; it is the safety net for a dead or stuck coordinator, not a
//!   pacing budget. `evaluation_deadline_secs` (300 s) starts when the
//!   coordinator picks the event up (`started_at`), so queue time never counts
//!   against evaluation and a burst the coordinator is still draining is not
//!   passed through untriaged.
//!
//! Both bounds fail open to `passthrough_timeout`; an event is never dropped
//! and never left queued forever.
//!
//! # Backlog pacing
//!
//! When `bg_coordinator_followup_triage` is on, pending follow-up groups are
//! enqueued oldest first, topping the active `followup_proposals` set up to
//! `followup_backlog_max_active` each pass rather than all at once. Live events
//! are never paced and the dispatcher claims them ahead of follow-up events
//! (see `WorkDb::active_bg_coordinator_events`). Batch progress is logged at
//! `info` so a flush is visible in the engine log.
//!
//! # Deferred-scope holds
//!
//! Held deferred-scope follow-ups are reviewed only while
//! `background_coordinator` is on (default off) and the origin has a pull
//! request. Fail-open of a `deferred_scope` event does not release the hold.
//! Every pass still files one `deferred_scope_review_stalled` attention for a
//! hold that has had no review event for the coordinator queue bound, whose
//! origin finished without a pull request, whose originating PR stayed
//! unreadable, or whose review retries are exhausted, so those items are
//! never silent in Backlog. Counted evaluation stalls and unreadable-origin
//! stalls retry after a long cool-down; archive the item to stop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boss_feature_flags::{FeatureFlagsStore, GATEKEEPER_PICKUP_DEADLINES_FLAG};
use boss_protocol::{GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS, GatekeeperEvent, GatekeeperTriggerKind};

// The work database reads this flag from its own metadata, so the two names
// must agree.
const _: () = {
    let (a, b) = (
        boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG.as_bytes(),
        boss_work_db::DECLARED_INCOMPLETE_DECISIONS_FLAG.as_bytes(),
    );
    assert!(a.len() == b.len());
    let mut i = 0;
    while i < a.len() {
        assert!(a[i] == b[i]);
        i += 1;
    }
};

use crate::work::{
    FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS, FollowupBacklogProgress, GATEKEEPER_EVALUATION_DEADLINE_SECS,
    GATEKEEPER_QUEUE_BOUND_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS, GatekeeperDeadlineBasis, GatekeeperPromotionSummary,
    GatekeeperStartupReconciliation, GatekeeperTimeoutBound, WorkDb,
};

pub type AvailabilityCheck = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CancelHook = Arc<dyn Fn(&GatekeeperPromotionSummary) + Send + Sync>;
pub type PromotedHook = Arc<dyn Fn(&GatekeeperPromotionSummary) + Send + Sync>;

fn default_available() -> AvailabilityCheck {
    Arc::new(|| false)
}

/// Running totals for one follow-up backlog drain, from the first pass that
/// found backlog until nothing is waiting or active.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct BacklogDrain {
    started_at: i64,
    enqueued: usize,
    timed_out_queue_bound: usize,
    timed_out_queued_deadline: usize,
    timed_out_evaluation_deadline: usize,
    last_logged: Option<(usize, usize, usize, usize, usize, usize)>,
}

#[derive(bon::Builder)]
pub struct GatekeeperTimeoutSweep {
    pub work_db: Arc<WorkDb>,
    pub feature_flags: Arc<FeatureFlagsStore>,
    /// Queued deadline from enqueue, used when `gatekeeper_pickup_deadlines`
    /// is off.
    #[builder(default = GATEKEEPER_QUEUED_DEADLINE_SECS)]
    pub queued_deadline_secs: i64,
    /// Queue bound from enqueue, used when `gatekeeper_pickup_deadlines` is on.
    #[builder(default = GATEKEEPER_QUEUE_BOUND_SECS)]
    pub queue_bound_secs: i64,
    /// Evaluation deadline: from enqueue when `gatekeeper_pickup_deadlines`
    /// is off, from coordinator pickup when it is on.
    #[builder(default = GATEKEEPER_EVALUATION_DEADLINE_SECS)]
    pub evaluation_deadline_secs: i64,
    /// Maximum active (`queued` plus `evaluating`) follow-up events the
    /// backlog enqueuer keeps at once.
    #[builder(default = FOLLOWUP_BACKLOG_MAX_ACTIVE_EVENTS)]
    pub followup_backlog_max_active: usize,
    #[builder(default = default_available())]
    pub is_available: AvailabilityCheck,
    pub on_cancel: Option<CancelHook>,
    pub on_promoted: Option<PromotedHook>,
    pub publisher: Option<Arc<dyn boss_execution_contracts::ExecutionPublisher>>,
    /// When set and true, skip overdue fail-open promotion. Isolated tests
    /// hold this until the coordinator has delivered the ACP prompt, so a
    /// one-second integer deadline cannot fire during session setup.
    pub pause_overdue_promotion: Option<Arc<AtomicBool>>,
    #[builder(skip)]
    backlog_drain: Mutex<Option<BacklogDrain>>,
}

/// What one sweep pass did, split by which bound fired.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    /// Total events promoted to passthrough, for any reason.
    pub promoted: usize,
    /// Events that exceeded the pickup-mode queue bound.
    pub timed_out_queue_bound: usize,
    /// Events that exceeded the enqueue-mode queued deadline.
    pub timed_out_queued: usize,
    /// Events that exceeded the evaluation deadline, including requeued events.
    pub timed_out_evaluating: usize,
}

impl SweepReport {
    fn from_promoted(promoted: &[GatekeeperPromotionSummary]) -> Self {
        let mut report = Self {
            promoted: promoted.len(),
            ..Self::default()
        };
        for summary in promoted {
            if summary.disposition != boss_protocol::GatekeeperDisposition::PassthroughTimeout {
                continue;
            }
            match summary.fired_bound {
                Some(GatekeeperTimeoutBound::QueueBound) => report.timed_out_queue_bound += 1,
                Some(GatekeeperTimeoutBound::QueuedDeadline) => report.timed_out_queued += 1,
                Some(GatekeeperTimeoutBound::EvaluationDeadline) => report.timed_out_evaluating += 1,
                _ => {}
            }
        }
        report
    }
}

impl crate::sweep_loop::SweepOutcome for SweepReport {
    fn has_activity(&self) -> bool {
        self.promoted > 0
    }

    fn log(&self) {
        tracing::warn!(
            promoted = self.promoted,
            timed_out_queue_bound = self.timed_out_queue_bound,
            timed_out_queued_deadline = self.timed_out_queued,
            timed_out_evaluating = self.timed_out_evaluating,
            "gatekeeper timeout sweep: promoted active events to fail-open passthrough",
        );
    }
}

pub fn spawn_loop(sweep: impl Into<Arc<GatekeeperTimeoutSweep>>) -> tokio::task::JoinHandle<()> {
    spawn_loop_with_interval(sweep, Duration::from_secs(GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS))
}

pub fn spawn_loop_with_interval(
    sweep: impl Into<Arc<GatekeeperTimeoutSweep>>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let sweep = sweep.into();
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let sweep = sweep.clone();
        async move {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            sweep.run_pass_report(now).await
        }
    })
}

impl GatekeeperTimeoutSweep {
    /// Whether the feature flag governing `trigger_kind` is enabled.
    ///
    /// Ordinary follow-up `candidate_review` events require `candidate_tasks`.
    /// Use [`Self::is_feature_enabled_for_event`] for a specific event so
    /// `deferred-scope:` origin reviews stay active on `background_coordinator`
    /// alone.
    pub fn is_feature_enabled(&self, trigger_kind: boss_protocol::GatekeeperTriggerKind) -> bool {
        match trigger_kind {
            GatekeeperTriggerKind::FleetEpisode => self
                .feature_flags
                .is_enabled(boss_feature_flags::FLEET_EPISODE_REVIEW_FLAG),
            GatekeeperTriggerKind::RequiredHumanSetup => {
                self.feature_flags.is_enabled("background_coordinator")
                    && self
                        .feature_flags
                        .is_enabled(&boss_work_db::human_setup::REQUIRED_HUMAN_SETUP_TASKS)
            }
            GatekeeperTriggerKind::CandidateReview => {
                self.feature_flags.is_enabled("background_coordinator")
                    && self.feature_flags.is_enabled("candidate_tasks")
            }
            other if other.is_ci_judgement() => self
                .feature_flags
                .is_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG),
            _ => self.feature_flags.is_enabled("background_coordinator"),
        }
    }

    /// Per-event flag check. Deferral-origin candidate reviews stay active
    /// whenever `background_coordinator` is on.
    pub fn is_feature_enabled_for_event(&self, event: &GatekeeperEvent) -> bool {
        if crate::work::candidate_review::event_reviews_deferral_origin_candidate(event) {
            return self.feature_flags.is_enabled("background_coordinator");
        }
        self.is_feature_enabled(event.trigger_kind)
    }

    fn is_ordinary_candidate_review_active(&self) -> bool {
        self.is_feature_enabled(GatekeeperTriggerKind::CandidateReview)
    }

    fn is_deferral_candidate_review_active(&self) -> bool {
        self.feature_flags.is_enabled("background_coordinator")
    }

    /// Deadline basis, queue bound and evaluation deadline for this pass.
    fn deadlines(&self) -> (GatekeeperDeadlineBasis, i64, i64) {
        if self.feature_flags.is_enabled(GATEKEEPER_PICKUP_DEADLINES_FLAG) {
            (
                GatekeeperDeadlineBasis::Pickup,
                self.queue_bound_secs,
                self.evaluation_deadline_secs,
            )
        } else {
            (
                GatekeeperDeadlineBasis::Enqueue,
                self.queued_deadline_secs,
                self.evaluation_deadline_secs,
            )
        }
    }

    /// Boot-time crash recovery: promote overdue events (or active events
    /// whose governing feature flag is disabled / coordinator unavailable) and
    /// return surviving `queued` / `evaluating` rows for dispatch or adoption.
    pub async fn run_startup_reconciliation(&self, now_epoch: i64) -> GatekeeperStartupReconciliation {
        if !self.is_any_gatekeeper_active() {
            let promoted = match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::warn!(?err, "gatekeeper startup recovery: unavailable promotion failed");
                    return GatekeeperStartupReconciliation::default();
                }
            };
            self.notify_promoted(&promoted).await;
            return GatekeeperStartupReconciliation {
                promoted,
                surviving_queued: Vec::new(),
                surviving_evaluating: Vec::new(),
            };
        }

        let mut disabled_promoted = self.promote_disabled_feature_events();
        let (basis, queued_bound, evaluation_deadline) = self.deadlines();
        let mut reconciliation = match self.work_db.reconcile_gatekeeper_events_on_startup_with_basis(
            now_epoch,
            basis,
            queued_bound,
            evaluation_deadline,
        ) {
            Ok(reconciliation) => reconciliation,
            Err(err) => {
                tracing::warn!(?err, "gatekeeper startup recovery: failed to reconcile active events");
                self.notify_promoted(&disabled_promoted).await;
                return GatekeeperStartupReconciliation {
                    promoted: disabled_promoted,
                    surviving_queued: Vec::new(),
                    surviving_evaluating: Vec::new(),
                };
            }
        };
        if !self.is_followup_triage_active() {
            if let Ok(followup_promoted) = self.work_db.promote_active_followup_gatekeeper_events_unavailable()
                && !followup_promoted.is_empty()
            {
                let promoted_ids: std::collections::HashSet<&str> =
                    followup_promoted.iter().map(|s| s.event_id.as_str()).collect();
                reconciliation
                    .surviving_queued
                    .retain(|e| !promoted_ids.contains(e.id.as_str()));
                reconciliation
                    .surviving_evaluating
                    .retain(|e| !promoted_ids.contains(e.id.as_str()));
                reconciliation.promoted.extend(followup_promoted);
            }
        } else {
            self.enqueue_followup_backlog(now_epoch, &reconciliation.promoted);
        }
        if self.is_deferral_candidate_review_active() && !self.is_ordinary_candidate_review_active() {
            if let Ok(candidate_promoted) = self.work_db.fail_open_ordinary_candidate_review_events()
                && !candidate_promoted.is_empty()
            {
                let promoted_ids: std::collections::HashSet<&str> =
                    candidate_promoted.iter().map(|s| s.event_id.as_str()).collect();
                reconciliation
                    .surviving_queued
                    .retain(|e| !promoted_ids.contains(e.id.as_str()));
                reconciliation
                    .surviving_evaluating
                    .retain(|e| !promoted_ids.contains(e.id.as_str()));
                reconciliation.promoted.extend(candidate_promoted);
            }
        } else if !self.is_ordinary_candidate_review_active()
            && let Ok(candidate_promoted) = self.work_db.promote_active_candidate_review_events_unavailable()
            && !candidate_promoted.is_empty()
        {
            let promoted_ids: std::collections::HashSet<&str> =
                candidate_promoted.iter().map(|s| s.event_id.as_str()).collect();
            reconciliation
                .surviving_queued
                .retain(|e| !promoted_ids.contains(e.id.as_str()));
            reconciliation
                .surviving_evaluating
                .retain(|e| !promoted_ids.contains(e.id.as_str()));
            reconciliation.promoted.extend(candidate_promoted);
        }
        disabled_promoted.append(&mut reconciliation.promoted);
        reconciliation.promoted = disabled_promoted;
        self.notify_promoted(&reconciliation.promoted).await;
        if !reconciliation.surviving_queued.is_empty() || !reconciliation.surviving_evaluating.is_empty() {
            tracing::info!(
                surviving_queued = reconciliation.surviving_queued.len(),
                surviving_evaluating = reconciliation.surviving_evaluating.len(),
                "gatekeeper startup recovery: retained unexpired active events",
            );
        }
        reconciliation
    }

    /// Execute one sweep pass at `now_epoch`. Returns the number of events
    /// promoted to passthrough.
    pub async fn run_pass(&self, now_epoch: i64) -> usize {
        self.run_pass_report(now_epoch).await.promoted
    }

    /// Execute one sweep pass at `now_epoch` and report what fired.
    pub async fn run_pass_report(&self, now_epoch: i64) -> SweepReport {
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG)
            && let Err(error) = self
                .work_db
                .reconcile_declared_incomplete_decisions(self.feature_flags.is_enabled("background_coordinator"))
        {
            tracing::warn!(%error, "Could not recover declared-incomplete decisions");
        }
        // Visibility for held deferred-scope items is independent of whether
        // the coordinator can currently review them. Enqueue still requires
        // `background_coordinator` and an origin pull request.
        if let Err(error) = self.work_db.file_deferred_scope_review_stalls() {
            tracing::warn!(%error, "Could not file stalled deferred scope review attentions");
        }
        let promoted = if !self.is_any_gatekeeper_active() {
            match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::error!(?err, "gatekeeper timeout sweep: unavailable promotion failed");
                    return SweepReport::default();
                }
            }
        } else {
            let mut promoted = self.promote_disabled_feature_events();
            if self.is_feature_enabled(GatekeeperTriggerKind::DeferredScope)
                && let Err(error) = self.work_db.enqueue_deferred_scope_reviews()
            {
                tracing::warn!(%error, "Could not enqueue held deferred scope reviews");
            }
            if self.is_feature_enabled(GatekeeperTriggerKind::RequiredHumanSetup)
                && let Err(error) = self.work_db.enqueue_required_human_setup_reviews()
            {
                tracing::warn!(%error, "Could not enqueue required human setup reviews");
            }
            if self.is_ordinary_candidate_review_active() {
                if let Err(error) = self.work_db.enqueue_candidate_reviews() {
                    tracing::warn!(%error, "Could not enqueue stored candidate reviews");
                }
            } else if self.is_deferral_candidate_review_active()
                && let Err(error) = self.work_db.enqueue_deferral_origin_candidate_reviews()
            {
                tracing::warn!(%error, "Could not enqueue deferred-scope candidate reviews");
            }
            if self.is_feature_enabled(GatekeeperTriggerKind::ProjectPlanReview)
                && let Err(error) = self.work_db.enqueue_project_plan_reviews()
            {
                tracing::warn!(%error, "Could not enqueue pending project plan editorial reviews");
            }
            if !self.overdue_promotion_paused() {
                let (basis, queued_bound, evaluation_deadline) = self.deadlines();
                match self.work_db.promote_overdue_gatekeeper_events_with_basis(
                    now_epoch,
                    basis,
                    queued_bound,
                    evaluation_deadline,
                ) {
                    Ok(mut overdue) => promoted.append(&mut overdue),
                    Err(err) => {
                        tracing::error!(?err, "gatekeeper timeout sweep: overdue promotion failed");
                        self.notify_promoted(&promoted).await;
                        return SweepReport::from_promoted(&promoted);
                    }
                }
            }
            if !self.is_followup_triage_active() {
                match self.work_db.promote_active_followup_gatekeeper_events_unavailable() {
                    Ok(followup_promoted) => promoted.extend(followup_promoted),
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            "gatekeeper timeout sweep: followup-triage disabled promotion failed"
                        );
                    }
                }
            } else {
                // After the overdue promotion above, so events that just failed
                // open free their slots for the next batch.
                self.enqueue_followup_backlog(now_epoch, &promoted);
            }
            if self.is_deferral_candidate_review_active() && !self.is_ordinary_candidate_review_active() {
                match self.work_db.fail_open_ordinary_candidate_review_events() {
                    Ok(candidate_promoted) => promoted.extend(candidate_promoted),
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            "gatekeeper timeout sweep: ordinary candidate-review disabled promotion failed"
                        );
                    }
                }
            } else if !self.is_ordinary_candidate_review_active() {
                match self.work_db.promote_active_candidate_review_events_unavailable() {
                    Ok(candidate_promoted) => promoted.extend(candidate_promoted),
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            "gatekeeper timeout sweep: candidate-review disabled promotion failed"
                        );
                    }
                }
            }
            promoted
        };
        self.notify_promoted(&promoted).await;
        SweepReport::from_promoted(&promoted)
    }

    /// Enqueue the next paced batch of pending follow-up groups and log drain
    /// progress. `promoted` is what this pass already failed open, used to
    /// attribute timeouts to the bound that fired.
    fn enqueue_followup_backlog(&self, now_epoch: i64, promoted: &[GatekeeperPromotionSummary]) {
        let progress = match self
            .work_db
            .enqueue_pending_followup_batches(self.followup_backlog_max_active)
        {
            Ok(progress) => progress,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "gatekeeper timeout sweep: failed to enqueue pending follow-up batches"
                );
                return;
            }
        };
        self.record_backlog_progress(now_epoch, &progress, promoted);
    }

    fn record_backlog_progress(
        &self,
        now_epoch: i64,
        progress: &FollowupBacklogProgress,
        promoted: &[GatekeeperPromotionSummary],
    ) {
        let (mut timed_out_queue, mut timed_out_queued_deadline, mut timed_out_evaluation) = (0usize, 0usize, 0usize);
        for summary in promoted {
            if summary.trigger_kind != GatekeeperTriggerKind::FollowupProposals
                || summary.disposition != boss_protocol::GatekeeperDisposition::PassthroughTimeout
            {
                continue;
            }
            match summary.fired_bound {
                Some(GatekeeperTimeoutBound::QueueBound) => timed_out_queue += 1,
                Some(GatekeeperTimeoutBound::QueuedDeadline) => timed_out_queued_deadline += 1,
                Some(GatekeeperTimeoutBound::EvaluationDeadline) => timed_out_evaluation += 1,
                _ => {}
            }
        }
        let mut guard = self.backlog_drain.lock().expect("backlog drain mutex poisoned");
        if guard.is_none() && progress.enqueued.is_empty() && progress.remaining == 0 {
            return;
        }
        let drain = guard.get_or_insert_with(|| BacklogDrain {
            started_at: now_epoch,
            enqueued: 0,
            timed_out_queue_bound: 0,
            timed_out_queued_deadline: 0,
            timed_out_evaluation_deadline: 0,
            last_logged: None,
        });
        drain.enqueued += progress.enqueued.len();
        drain.timed_out_queue_bound += timed_out_queue;
        drain.timed_out_queued_deadline += timed_out_queued_deadline;
        drain.timed_out_evaluation_deadline += timed_out_evaluation;
        let evaluated = self
            .work_db
            .count_followup_events_resolved_since(drain.started_at)
            .unwrap_or(0);
        let snapshot = (
            drain.enqueued,
            progress.remaining,
            evaluated,
            drain.timed_out_queue_bound,
            drain.timed_out_queued_deadline,
            drain.timed_out_evaluation_deadline,
        );
        let finished = progress.remaining == 0 && progress.active == 0;
        if drain.last_logged != Some(snapshot) || finished {
            tracing::info!(
                enqueued_now = progress.enqueued.len(),
                enqueued_total = drain.enqueued,
                active = progress.active,
                remaining_backlog = progress.remaining,
                evaluated = evaluated,
                timed_out_queue_bound = drain.timed_out_queue_bound,
                timed_out_queued_deadline = drain.timed_out_queued_deadline,
                timed_out_evaluation_deadline = drain.timed_out_evaluation_deadline,
                finished,
                "gatekeeper follow-up backlog batch progress",
            );
            drain.last_logged = Some(snapshot);
        }
        if finished {
            *guard = None;
        }
    }

    fn is_any_gatekeeper_active(&self) -> bool {
        (self.is_available)()
            && (self.feature_flags.is_enabled("background_coordinator")
                || self
                    .feature_flags
                    .is_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG))
    }

    fn promote_disabled_feature_events(&self) -> Vec<GatekeeperPromotionSummary> {
        let mut promoted = Vec::new();
        if !self.feature_flags.is_enabled("background_coordinator") {
            match self
                .work_db
                .promote_active_gatekeeper_events_unavailable_matching(false)
            {
                Ok(mut items) => promoted.append(&mut items),
                Err(err) => tracing::error!(
                    ?err,
                    "gatekeeper timeout sweep: worker-event unavailable promotion failed"
                ),
            }
        }
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG)
        {
            match self.work_db.promote_active_gatekeeper_events_unavailable_matching(true) {
                Ok(mut items) => promoted.append(&mut items),
                Err(err) => tracing::error!(?err, "gatekeeper timeout sweep: ci-event unavailable promotion failed"),
            }
        }
        promoted
    }

    fn is_followup_triage_active(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG)
    }

    pub(crate) fn fleet_evaluation_overdue(&self, event: &GatekeeperEvent) -> bool {
        !self.overdue_promotion_paused()
            && event
                .started_at
                .as_deref()
                .and_then(|time| time.parse::<i64>().ok())
                .is_some_and(|started| {
                    boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(started)
                        >= self.evaluation_deadline_secs
                })
    }

    fn overdue_promotion_paused(&self) -> bool {
        self.pause_overdue_promotion
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    pub async fn notify_promoted(&self, promoted: &[GatekeeperPromotionSummary]) {
        for summary in promoted {
            if let (Some(publisher), Some((attention, group))) = (&self.publisher, &summary.question_attention) {
                publisher
                    .publish_frontend_event_on_product(
                        &group.product_id,
                        boss_protocol::FrontendEvent::AttentionCreated {
                            attention: attention.clone(),
                            group: group.clone(),
                        },
                    )
                    .await;
            }
            if let Some(on_cancel) = &self.on_cancel {
                on_cancel(summary);
            }
            if let Some(on_promoted) = &self.on_promoted {
                on_promoted(summary);
            }
        }
    }
}

#[cfg(test)]
mod backlog_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use boss_protocol::{
        CreateExecutionInput, ExecutionKind, GatekeeperDisposition, GatekeeperEventState, GatekeeperTriggerKind,
        OperatorAnswerType, OperatorQuestion, OperatorQuestionProvenanceOrigin, OperatorQuestionStatus, ProposalKind,
        RunDoneOutcome, RunDoneProposalPayload, Task, WorkItem,
    };

    use super::*;
    use crate::test_support::{create_active_chore, create_product, open_db};
    use crate::work::{ProposalApplyFlags, SubmitWorkerProposalInput};

    fn test_question() -> OperatorQuestion {
        OperatorQuestion {
            text: "Approve running the live integration suite?".to_owned(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: "Context:\nNeeds live credentials.\nYes:\nRun live tests.\nNo:\nKeep hermetic only.\nRecommendation:\nI recommend Yes because it verifies the boundary.".to_owned(),
        }
    }

    fn load_task(db: &WorkDb, id: &str) -> Task {
        match db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task,
            other => panic!("expected task or chore, got {other:?}"),
        }
    }

    fn seed_pending_question(db: &WorkDb) -> (String, String, String) {
        seed_question(db, false)
    }

    fn seed_question(db: &WorkDb, unparkable: bool) -> (String, String, String) {
        let product = create_product(db);
        let chore = create_active_chore(db, &product, "Pending gatekeeper item");
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        if unparkable {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore])
                .unwrap();
        }
        let q = test_question();
        let payload = serde_json::to_string(&RunDoneProposalPayload {
            outcome: RunDoneOutcome::Blocked,
            summary: "Blocked on credential decision".to_owned(),
            question: Some(q.clone()),
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        let outcome = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &exec.id,
                    work_item_id: &chore,
                    kind: ProposalKind::RunDone,
                    payload_json: &payload,
                    idempotency_key: "done-1",
                },
                ProposalApplyFlags {
                    background_coordinator: true,
                    ..ProposalApplyFlags::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(outcome.proposal.state, boss_protocol::ProposalState::Applied);
        db.record_worker_awaiting_operator_answer(&exec.id, "blocked", &q)
            .unwrap()
            .unwrap();
        let event = db.get_active_gatekeeper_event_for_item(&chore).unwrap().unwrap();
        (chore, exec.id, event.id)
    }

    fn flags_with_gatekeeper(dir: &tempfile::TempDir) -> Arc<FeatureFlagsStore> {
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.load().unwrap();
        flags.set("background_coordinator", true).unwrap();
        flags
    }

    #[tokio::test]
    async fn paused_overdue_promotion_leaves_active_events_untouched() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);
        let (_chore, _exec, event_id) = seed_pending_question(&db);
        let created_at: i64 = db
            .get_gatekeeper_event(&event_id)
            .unwrap()
            .unwrap()
            .created_at
            .parse()
            .unwrap();
        let pause = Arc::new(AtomicBool::new(true));
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| true))
            .queued_deadline_secs(1)
            .evaluation_deadline_secs(1)
            .pause_overdue_promotion(pause.clone())
            .build();

        assert_eq!(sweep.run_pass(created_at + 30).await, 0);
        assert_eq!(
            db.get_gatekeeper_event(&event_id).unwrap().unwrap().state,
            GatekeeperEventState::Queued
        );

        pause.store(false, Ordering::Release);
        assert_eq!(sweep.run_pass(created_at + 30).await, 1);
        assert_eq!(
            db.get_gatekeeper_event(&event_id).unwrap().unwrap().disposition,
            Some(GatekeeperDisposition::PassthroughTimeout)
        );
    }

    #[tokio::test]
    async fn timeout_sweep_promotes_overdue_queued_and_evaluating_events_to_open_cards() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);

        let (chore, _exec, event_id) = seed_pending_question(&db);
        let created_at: i64 = db
            .get_gatekeeper_event(&event_id)
            .unwrap()
            .unwrap()
            .created_at
            .parse()
            .unwrap();

        let cancels = Arc::new(AtomicUsize::new(0));
        let cancels_cb = cancels.clone();
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags.clone())
            .is_available(Arc::new(|| true))
            .on_cancel(Arc::new(move |_| {
                cancels_cb.fetch_add(1, Ordering::SeqCst);
            }))
            .build();

        // Within queued deadline: remains queued & invisible on board.
        assert_eq!(
            sweep.run_pass(created_at + GATEKEEPER_QUEUED_DEADLINE_SECS - 1).await,
            0
        );
        assert!(load_task(&db, &chore).operator_question.is_none());

        // Move into evaluating: past queued deadline (180s) does NOT time out evaluating (300s).
        db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-1"))
            .unwrap()
            .unwrap();
        assert_eq!(
            sweep.run_pass(created_at + GATEKEEPER_QUEUED_DEADLINE_SECS + 10).await,
            0
        );
        assert!(load_task(&db, &chore).operator_question.is_none());

        // At evaluation deadline (300s): atomically promotes to open card with provenance.
        assert_eq!(
            sweep.run_pass(created_at + GATEKEEPER_EVALUATION_DEADLINE_SECS).await,
            1
        );
        assert_eq!(cancels.load(Ordering::SeqCst), 1);

        let task = load_task(&db, &chore);
        assert_eq!(task.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
        let view = task.operator_question.expect("card must be visible after timeout");
        let prov = view.provenance.expect("provenance must be projected");
        assert_eq!(prov.gatekeeper_event_id, event_id);
        assert_eq!(prov.origin, OperatorQuestionProvenanceOrigin::PassthroughTimeout);
        assert!(prov.original_question.is_some());

        let event = db.get_gatekeeper_event(&event_id).unwrap().unwrap();
        assert_eq!(event.state, GatekeeperEventState::Passthrough);
        assert_eq!(event.disposition, Some(GatekeeperDisposition::PassthroughTimeout));
        assert_eq!(
            db.list_operator_questions(&chore).unwrap()[0].status,
            OperatorQuestionStatus::Open
        );
    }

    #[tokio::test]
    async fn disabling_flag_or_unavailable_coordinator_promotes_active_events_immediately() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);

        let (chore1, _e1, ev1) = seed_pending_question(&db);
        let available = Arc::new(AtomicBool::new(false));
        let avail_cb = available.clone();
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags.clone())
            .is_available(Arc::new(move || avail_cb.load(Ordering::SeqCst)))
            .build();

        // Unavailable coordinator fails open immediately even at t = 0.
        assert_eq!(sweep.run_pass(0).await, 1);
        let ev1_after = db.get_gatekeeper_event(&ev1).unwrap().unwrap();
        assert_eq!(
            ev1_after.disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        let view1 = load_task(&db, &chore1).operator_question.unwrap();
        assert_eq!(
            view1.provenance.unwrap().origin,
            OperatorQuestionProvenanceOrigin::PassthroughUnavailable
        );

        // Now coordinator is healthy, seed another pending question, then flip kill switch OFF.
        available.store(true, Ordering::SeqCst);
        let (chore2, _e2, ev2) = seed_pending_question(&db);
        flags.set("background_coordinator", false).unwrap();
        assert_eq!(sweep.run_pass(0).await, 1);
        let ev2_after = db.get_gatekeeper_event(&ev2).unwrap().unwrap();
        assert_eq!(
            ev2_after.disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        assert!(load_task(&db, &chore2).operator_question.is_some());
    }

    #[tokio::test]
    async fn coordinator_off_files_stalled_attention_for_a_held_deferred_scope_item() {
        use crate::work::deferred_scope_triage::HELD_WITHOUT_REVIEW_SECS;
        use boss_engine_storage_values::attention_kinds::DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND;

        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
        flags.load().unwrap();
        flags.set("background_coordinator", false).unwrap();

        let product = create_product(&db);
        let origin = create_active_chore(&db, &product, "Origin change");
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(origin.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/77' WHERE id = ?1",
                [&origin],
            )
            .unwrap();
        let attention = db
            .create_attention_item(boss_work_db::CreateAttentionItemInput {
                execution_id: Some(exec.id.clone()),
                work_item_id: None,
                kind: "deferred_scope".into(),
                status: None,
                title: "parser recovery".into(),
                body_markdown: "[deferred-scope] summary=\"parser recovery\" reason=\"Separate parser change\"".into(),
                resolved_at: None,
            })
            .unwrap();
        let (_, followup) = db.create_task_from_deferred_scope_attention(&attention.id).unwrap();
        let followup_id = followup.id;

        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| false))
            .build();
        sweep.run_pass_report(0).await;
        assert!(
            db.list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
                .unwrap()
                .is_empty()
        );

        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET created_at = CAST(strftime('%s', 'now') AS INTEGER) - ?2 WHERE id = ?1",
                rusqlite::params![followup_id, HELD_WITHOUT_REVIEW_SECS],
            )
            .unwrap();
        sweep.run_pass_report(0).await;
        let attentions = db
            .list_open_attention_items_of_kind(DEFERRED_SCOPE_REVIEW_STALLED_ATTENTION_KIND)
            .unwrap();
        assert_eq!(attentions.len(), 1);
        assert_eq!(attentions[0].work_item_id.as_deref(), Some(followup_id.as_str()));
        assert!(attentions[0].title.contains("has not started"));
        assert!(db.get_active_gatekeeper_event_for_item(&followup_id).unwrap().is_none());
    }

    #[tokio::test]
    async fn startup_reconciliation_promotes_expired_and_retains_unexpired_events() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);

        let (chore_old, _e1, ev_old) = seed_pending_question(&db);
        let (chore_fresh, _e2, ev_fresh) = seed_pending_question(&db);
        let now: i64 = db
            .get_gatekeeper_event(&ev_fresh)
            .unwrap()
            .unwrap()
            .created_at
            .parse()
            .unwrap();
        // Backdate ev_old so it expired while the engine was down.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE gatekeeper_events SET created_at = ?2 WHERE id = ?1",
                rusqlite::params![ev_old, (now - GATEKEEPER_QUEUED_DEADLINE_SECS - 10).to_string()],
            )
            .unwrap();

        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| true))
            .build();
        let rec = sweep.run_startup_reconciliation(now).await;

        assert_eq!(rec.promoted.len(), 1);
        assert_eq!(rec.promoted[0].event_id, ev_old);
        assert_eq!(rec.surviving_queued.len(), 1);
        assert_eq!(rec.surviving_queued[0].id, ev_fresh);
        assert!(rec.surviving_evaluating.is_empty());

        assert!(load_task(&db, &chore_old).operator_question.is_some());
        assert!(load_task(&db, &chore_fresh).operator_question.is_none());
    }
    #[tokio::test]
    async fn withdrawn_unparkable_question_is_preserved_once_without_timeout_passthrough() {
        for startup in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let (dir, db, _, chore, exec) = boss_engine_completion::tests::fixture(workspace.path());
            let flags = flags_with_gatekeeper(&dir);
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&chore])
                .unwrap();
            let payload =
                serde_json::json!({ "outcome": "blocked", "summary": "Fixture decision", "question": test_question() });
            let applied = db
                .submit_worker_proposal_with_apply_flags(
                    SubmitWorkerProposalInput {
                        execution_id: &exec,
                        work_item_id: &chore,
                        kind: ProposalKind::RunDone,
                        payload_json: &payload.to_string(),
                        idempotency_key: "completion-timeout",
                    },
                    ProposalApplyFlags {
                        background_coordinator: true,
                        ..ProposalApplyFlags::default()
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(applied.proposal.state, boss_protocol::ProposalState::Applied);
            let harness = boss_engine_completion::tests::TestHarness::new(
                db.clone(),
                boss_engine_completion::tests::StubPrDetector::ok(None),
            );
            let outcome = harness
                .handler
                .with_feature_flags(flags.clone())
                .finalize_declared_run_done(&exec, RunDoneOutcome::Blocked)
                .await;
            assert!(matches!(
                outcome,
                boss_engine_completion::StopOutcome::RunDoneDeclaredWithoutDelivery { .. }
            ));
            assert!(!db.get_execution(&exec).unwrap().status.is_live());
            assert!(db.get_active_gatekeeper_event_for_item(&chore).unwrap().is_none());
            let event = db.list_gatekeeper_events_for_item(&chore).unwrap().remove(0);
            assert_eq!(event.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
            let event_id = event.id;
            let publisher = Arc::new(crate::test_support::RecordingPublisher::default());
            let sweep = GatekeeperTimeoutSweep::builder()
                .work_db(db.clone())
                .feature_flags(flags)
                .is_available(Arc::new(|| true))
                .publisher(publisher.clone())
                .build();
            let created: i64 = db
                .get_gatekeeper_event(&event_id)
                .unwrap()
                .unwrap()
                .created_at
                .parse()
                .unwrap();
            if startup {
                assert_eq!(sweep.run_startup_reconciliation(created + 180).await.promoted.len(), 0);
            } else {
                assert_eq!(sweep.run_pass(created + 180).await, 0);
            }
            assert!(publisher.typed_events.lock().await.is_empty());
            assert_eq!(applied.preserved_attentions.len(), 1);
            let (attention, group) = &applied.preserved_attentions[0];
            assert_eq!(&load_task(&db, &chore).product_id, &group.product_id);
            assert_eq!(db.list_attentions_for_group(&group.id).unwrap()[0].id, attention.id);
            assert_eq!(sweep.run_pass(created + 181).await, 0);
        }
    }
    #[tokio::test]
    async fn missing_availability_probe_fails_open_without_waiting_for_deadline() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);
        let (_, _, event_id) = seed_pending_question(&db);
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .build();
        assert_eq!(sweep.run_pass(0).await, 1);
        assert_eq!(
            db.get_gatekeeper_event(&event_id).unwrap().unwrap().disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
    }

    #[tokio::test]
    async fn disabling_followup_triage_flag_fails_open_active_followup_events_only() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);
        flags
            .set(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG, true)
            .unwrap();

        let (q_chore, _q_exec, q_event) = seed_pending_question(&db);
        let product = load_task(&db, &q_chore).product_id;
        let fu_chore = create_active_chore(&db, &product, "Followup origin");
        let fu_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(fu_chore.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&fu_exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        let fu_payload = serde_json::json!({
            "proposed_name": "Follow-on cleanup",
            "proposed_description": "Clean up leftover code.",
            "rationale": "Out of scope"
        })
        .to_string();
        let outcome = db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &fu_exec.id,
                    work_item_id: &fu_chore,
                    kind: ProposalKind::FollowupTask,
                    payload_json: &fu_payload,
                    idempotency_key: "fu-kill-switch-1",
                },
                ProposalApplyFlags {
                    background_coordinator: true,
                    bg_coordinator_followup_triage: true,
                    ..ProposalApplyFlags::default()
                },
            )
            .unwrap()
            .unwrap();
        let group_id = outcome.staged_followup.unwrap().1.id;
        let fu_event = db.get_active_gatekeeper_event_for_item(&fu_chore).unwrap().unwrap().id;

        // Flip ONLY `bg_coordinator_followup_triage` off while `background_coordinator` stays on.
        flags
            .set(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG, false)
            .unwrap();
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| true))
            .build();
        assert_eq!(sweep.run_pass(0).await, 1);

        // Follow-up event failed open; attention group stays open for human review.
        let fu_after = db.get_gatekeeper_event(&fu_event).unwrap().unwrap();
        assert_eq!(fu_after.state, GatekeeperEventState::Passthrough);
        assert_eq!(
            fu_after.disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        assert_eq!(db.get_attention_group(&group_id).unwrap().state, "open");

        // Unrelated operator_question event stays queued because background_coordinator is still on.
        assert_eq!(
            db.get_gatekeeper_event(&q_event).unwrap().unwrap().state,
            GatekeeperEventState::Queued
        );
    }

    #[tokio::test]
    async fn disabling_candidate_tasks_flag_fails_open_active_candidate_review_events() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        let flags = flags_with_gatekeeper(&dir);
        flags.set("candidate_tasks", true).unwrap();

        let (q_chore, _q_exec, q_event) = seed_pending_question(&db);
        let product = load_task(&db, &q_chore).product_id;
        let origin = create_active_chore(&db, &product, "Candidate origin");
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(origin.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/95' WHERE id = ?1",
                [&origin],
            )
            .unwrap();
        let payload = serde_json::json!({
            "proposed_name": "Repair widget parser",
            "proposed_description": "Widget parser drops the final record",
            "rationale": "Reproduced a dropped record"
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec.id,
                work_item_id: &origin,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: "cand-kill-switch-1",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                candidate_tasks: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
        let review_event = db.get_active_gatekeeper_event_for_item(&origin).unwrap().unwrap();
        assert_eq!(review_event.trigger_kind, GatekeeperTriggerKind::CandidateReview);

        flags.set("candidate_tasks", false).unwrap();
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| true))
            .build();
        assert!(!sweep.is_feature_enabled(GatekeeperTriggerKind::CandidateReview));
        assert_eq!(sweep.run_pass(0).await, 1);

        let after = db.get_gatekeeper_event(&review_event.id).unwrap().unwrap();
        assert_eq!(after.state, GatekeeperEventState::Passthrough);
        assert_eq!(after.disposition, Some(GatekeeperDisposition::PassthroughUnavailable));
        assert_eq!(
            db.get_gatekeeper_event(&q_event).unwrap().unwrap().state,
            GatekeeperEventState::Queued
        );
    }

    #[tokio::test]
    async fn deferral_origin_candidate_reviews_stay_active_when_candidate_tasks_is_off() {
        let (dir, db) = open_db();
        let db = Arc::new(db);
        db.set_bg_coordinator_available(true).unwrap();
        let flags = flags_with_gatekeeper(&dir);
        flags.set("candidate_tasks", true).unwrap();

        let (q_chore, _q_exec, q_event) = seed_pending_question(&db);
        let product = load_task(&db, &q_chore).product_id;

        let ordinary_origin = create_active_chore(&db, &product, "Ordinary candidate origin");
        let ordinary_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(ordinary_origin.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&ordinary_exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/96' WHERE id = ?1",
                [&ordinary_origin],
            )
            .unwrap();
        let followup_payload = serde_json::json!({
            "proposed_name": "Repair widget parser",
            "proposed_description": "Widget parser drops the final record",
            "rationale": "Reproduced a dropped record"
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &ordinary_exec.id,
                work_item_id: &ordinary_origin,
                kind: ProposalKind::FollowupTask,
                payload_json: &followup_payload,
                idempotency_key: "ordinary-cand-1",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                candidate_tasks: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
        let ordinary_event = db
            .get_active_gatekeeper_event_for_item(&ordinary_origin)
            .unwrap()
            .unwrap();
        assert_eq!(ordinary_event.trigger_kind, GatekeeperTriggerKind::CandidateReview);

        let deferral_origin = create_active_chore(&db, &product, "Deferral candidate origin");
        let deferral_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(deferral_origin.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&deferral_exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/97' WHERE id = ?1",
                [&deferral_origin],
            )
            .unwrap();
        let later_payload = serde_json::json!({
            "category": "later",
            "summary": "Add chunked backpressure tests",
            "reason": "Separate pass after streaming lands",
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &deferral_exec.id,
                work_item_id: &deferral_origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &later_payload,
                idempotency_key: "deferral-cand-1",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..ProposalApplyFlags::default()
            },
        )
        .unwrap()
        .unwrap();
        let deferral_event = db
            .get_active_gatekeeper_event_for_item(&deferral_origin)
            .unwrap()
            .unwrap();
        assert_eq!(deferral_event.trigger_kind, GatekeeperTriggerKind::CandidateReview);

        let retry_origin = create_active_chore(&db, &product, "Retry deferral origin");
        let retry_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(retry_origin.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        db.start_execution_run(&retry_exec.id, "w", "s", "lease", "ws", "/tmp/ws")
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/98' WHERE id = ?1",
                [&retry_origin],
            )
            .unwrap();
        let retry_payload = serde_json::json!({
            "category": "later",
            "summary": "Split screenshot capture from the merge popover",
            "reason": "Needs a dedicated visual pass",
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &retry_exec.id,
                work_item_id: &retry_origin,
                kind: ProposalKind::DeferredScope,
                payload_json: &retry_payload,
                idempotency_key: "deferral-cand-retry",
            },
            ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
        assert!(
            db.get_active_gatekeeper_event_for_item(&retry_origin)
                .unwrap()
                .is_none()
        );

        flags.set("candidate_tasks", false).unwrap();
        let sweep = GatekeeperTimeoutSweep::builder()
            .work_db(db.clone())
            .feature_flags(flags)
            .is_available(Arc::new(|| true))
            .build();
        assert!(!sweep.is_feature_enabled(GatekeeperTriggerKind::CandidateReview));
        assert!(sweep.is_feature_enabled_for_event(&deferral_event));
        assert!(!sweep.is_feature_enabled_for_event(&ordinary_event));
        assert_eq!(sweep.run_pass(0).await, 1);

        let ordinary_after = db.get_gatekeeper_event(&ordinary_event.id).unwrap().unwrap();
        assert_eq!(ordinary_after.state, GatekeeperEventState::Passthrough);
        assert_eq!(
            ordinary_after.disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        let deferral_after = db.get_gatekeeper_event(&deferral_event.id).unwrap().unwrap();
        assert_eq!(deferral_after.state, GatekeeperEventState::Queued);
        let retry_event = db
            .get_active_gatekeeper_event_for_item(&retry_origin)
            .unwrap()
            .expect("sweep must retry deferred-scope candidate reviews while candidate_tasks is off");
        assert_eq!(retry_event.trigger_kind, GatekeeperTriggerKind::CandidateReview);
        assert_eq!(retry_event.state, GatekeeperEventState::Queued);
        assert_eq!(
            db.get_gatekeeper_event(&q_event).unwrap().unwrap().state,
            GatekeeperEventState::Queued
        );

        let startup = sweep.run_startup_reconciliation(0).await;
        assert!(
            startup
                .surviving_queued
                .iter()
                .any(|event| event.id == deferral_event.id),
            "startup reconciliation must keep deferred-scope reviews queued: {startup:?}"
        );
        assert!(
            !startup
                .surviving_queued
                .iter()
                .any(|event| event.id == ordinary_event.id),
            "startup reconciliation must not revive ordinary candidate reviews: {startup:?}"
        );
    }
}
