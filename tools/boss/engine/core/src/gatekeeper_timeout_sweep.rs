//! Deterministic fail-open promoter for `gatekeeper_events`.
//!
//! Runs on [`crate::sweep_loop::spawn_sweep_loop`] every 15 seconds and once on
//! engine boot (crash recovery). Any `gatekeeper_events` row still in `queued`
//! past `queued_deadline_secs` (180 s default) or `evaluating` past
//! `evaluation_deadline_secs` (300 s default) — or any active event when
//! `background_coordinator` is disabled or the background coordinator is
//! unavailable — is atomically promoted to `passthrough` so no worker question
//! is ever dropped or stranded.

use std::sync::Arc;
use std::time::Duration;

use boss_feature_flags::FeatureFlagsStore;
use boss_protocol::GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS;

use crate::work::{
    GATEKEEPER_EVALUATION_DEADLINE_SECS, GATEKEEPER_QUEUED_DEADLINE_SECS, GatekeeperPromotionSummary,
    GatekeeperStartupReconciliation, WorkDb,
};

pub type AvailabilityCheck = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CancelHook = Arc<dyn Fn(&GatekeeperPromotionSummary) + Send + Sync>;
pub type PromotedHook = Arc<dyn Fn(&GatekeeperPromotionSummary) + Send + Sync>;

fn default_available() -> AvailabilityCheck {
    Arc::new(|| false)
}

#[derive(bon::Builder)]
pub struct GatekeeperTimeoutSweep {
    pub work_db: Arc<WorkDb>,
    pub feature_flags: Arc<FeatureFlagsStore>,
    #[builder(default = GATEKEEPER_QUEUED_DEADLINE_SECS)]
    pub queued_deadline_secs: i64,
    #[builder(default = GATEKEEPER_EVALUATION_DEADLINE_SECS)]
    pub evaluation_deadline_secs: i64,
    #[builder(default = default_available())]
    pub is_available: AvailabilityCheck,
    pub on_cancel: Option<CancelHook>,
    pub on_promoted: Option<PromotedHook>,
    pub publisher: Option<Arc<dyn boss_execution_contracts::ExecutionPublisher>>,
}

struct SweepOutcome(usize);

impl crate::sweep_loop::SweepOutcome for SweepOutcome {
    fn has_activity(&self) -> bool {
        self.0 > 0
    }

    fn log(&self) {
        tracing::warn!(
            promoted = self.0,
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
            SweepOutcome(sweep.run_pass(now).await)
        }
    })
}

impl GatekeeperTimeoutSweep {
    /// Whether the feature flag governing `trigger_kind` is enabled.
    pub fn is_feature_enabled(&self, trigger_kind: boss_protocol::GatekeeperTriggerKind) -> bool {
        if trigger_kind.is_ci_judgement() {
            self.feature_flags
                .is_enabled(boss_feature_flags::CI_BG_COORDINATOR_JUDGEMENT_FLAG)
        } else {
            self.feature_flags.is_enabled("background_coordinator")
        }
    }

    /// Materialize cards for work items still blocked by a passed-through
    /// event that has none, independent of gatekeeper availability.
    fn backfill_passthrough_cards(&self) -> Vec<GatekeeperPromotionSummary> {
        match self.work_db.backfill_passthrough_cards_on_startup() {
            Ok(backfilled) => {
                if !backfilled.is_empty() {
                    tracing::info!(
                        backfilled = backfilled.len(),
                        "gatekeeper startup backfill: materialized cards for blocked passthrough items",
                    );
                }
                backfilled
            }
            Err(err) => {
                tracing::error!(
                    ?err,
                    "gatekeeper startup backfill: failed to materialize cards for blocked passthrough items"
                );
                Vec::new()
            }
        }
    }

    /// Boot-time crash recovery: promote overdue events (or active events
    /// whose governing feature flag is disabled / coordinator unavailable) and
    /// backfill cards for any work item currently blocked by a previously
    /// passed-through event that has no card, and return surviving `queued` /
    /// `evaluating` rows for dispatch or adoption.
    pub async fn run_startup_reconciliation(&self, now_epoch: i64) -> GatekeeperStartupReconciliation {
        if !self.is_any_gatekeeper_active() {
            let mut promoted = match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::warn!(?err, "gatekeeper startup recovery: unavailable promotion failed");
                    return GatekeeperStartupReconciliation::default();
                }
            };
            promoted.extend(self.backfill_passthrough_cards());
            self.notify_promoted(&promoted).await;
            return GatekeeperStartupReconciliation {
                promoted,
                surviving_queued: Vec::new(),
                surviving_evaluating: Vec::new(),
            };
        }

        let mut disabled_promoted = self.promote_disabled_feature_events();
        let mut reconciliation = match self.work_db.reconcile_gatekeeper_events_on_startup(
            now_epoch,
            self.queued_deadline_secs,
            self.evaluation_deadline_secs,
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
        } else if let Err(err) = self.work_db.enqueue_pending_followup_batches() {
            tracing::warn!(
                ?err,
                "gatekeeper startup recovery: failed to enqueue pending follow-up batches"
            );
        }
        reconciliation.promoted.extend(self.backfill_passthrough_cards());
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
        let promoted = if !self.is_any_gatekeeper_active() {
            match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::error!(?err, "gatekeeper timeout sweep: unavailable promotion failed");
                    return 0;
                }
            }
        } else {
            let mut promoted = self.promote_disabled_feature_events();
            promoted = match self.work_db.promote_overdue_gatekeeper_events(
                now_epoch,
                self.queued_deadline_secs,
                self.evaluation_deadline_secs,
            ) {
                Ok(mut overdue) => {
                    promoted.append(&mut overdue);
                    promoted
                }
                Err(err) => {
                    tracing::error!(?err, "gatekeeper timeout sweep: overdue promotion failed");
                    self.notify_promoted(&promoted).await;
                    return promoted.len();
                }
            };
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
            } else if let Err(err) = self.work_db.enqueue_pending_followup_batches() {
                tracing::warn!(
                    ?err,
                    "gatekeeper timeout sweep: failed to enqueue pending follow-up batches"
                );
            }
            promoted
        };
        self.notify_promoted(&promoted).await;
        promoted.len()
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
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use boss_protocol::{
        CreateExecutionInput, ExecutionKind, GatekeeperDisposition, GatekeeperEventState, OperatorAnswerType,
        OperatorQuestion, OperatorQuestionProvenanceOrigin, OperatorQuestionStatus, ProposalKind, RunDoneOutcome,
        RunDoneProposalPayload, Task, WorkItem,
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
    async fn startup_reconciliation_backfills_blocked_passthrough_items_regardless_of_availability() {
        for coordinator_active in [false, true] {
            let (dir, db) = open_db();
            let db = Arc::new(db);
            let flags = flags_with_gatekeeper(&dir);
            if !coordinator_active {
                flags.set("background_coordinator", false).unwrap();
            }
            let product = create_product(&db);
            let chore = create_active_chore(&db, &product, "Stuck passed-through review revision");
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
            let reason = "Resolve the dependency order between #4357 and #4373 before implementing finding C1";
            {
                let conn = db.connect().unwrap();
                conn.execute(
                    "UPDATE tasks
                     SET status = 'blocked',
                         blocked_reason = 'worker_failed',
                         blocked_detail = ?2,
                         pr_url = 'https://github.com/spinyfin/mono/pull/4373'
                     WHERE id = ?1",
                    rusqlite::params![chore, reason],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO gatekeeper_events (
                        id, work_item_id, product_id, execution_id, trigger_kind,
                        original_payload_json, task_snapshot_updated_at, task_description_sha256,
                        state, disposition, created_at, resolved_at
                     ) VALUES (
                        'gk_stuck', ?1, ?2, ?3, 'declared_blocked', ?4, '100', 'sha',
                        'passthrough', 'passthrough_unavailable', '100', '100'
                     )",
                    rusqlite::params![
                        chore,
                        product,
                        exec.id,
                        serde_json::json!({"execution_id": exec.id, "diagnostic": reason}).to_string()
                    ],
                )
                .unwrap();
            }
            let sweep = GatekeeperTimeoutSweep::builder()
                .work_db(db.clone())
                .feature_flags(flags)
                .is_available(Arc::new(move || coordinator_active))
                .build();
            let rec = sweep.run_startup_reconciliation(500).await;
            assert_eq!(rec.promoted.len(), 1);
            let after = load_task(&db, &chore);
            assert_eq!(after.blocked_reason.as_deref(), Some("awaiting_operator_answer"));
            let card = after.operator_question.expect("startup backfill must create card");
            assert!(card.explanation.contains(reason), "{}", card.explanation);
            // Second startup reconciliation is a no-op (idempotent).
            let rec2 = sweep.run_startup_reconciliation(501).await;
            assert!(rec2.promoted.is_empty());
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
}
