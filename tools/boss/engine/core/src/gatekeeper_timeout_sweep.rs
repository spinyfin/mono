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
    Arc::new(|| true)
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

pub fn spawn_loop(sweep: GatekeeperTimeoutSweep) -> tokio::task::JoinHandle<()> {
    let sweep = Arc::new(sweep);
    crate::sweep_loop::spawn_sweep_loop(Duration::from_secs(GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS), move || {
        let sweep = sweep.clone();
        async move {
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            SweepOutcome(sweep.run_pass(now))
        }
    })
}

impl GatekeeperTimeoutSweep {
    /// Boot-time crash recovery: promote overdue events (or all active events
    /// if `background_coordinator` is disabled / unavailable) and return any
    /// surviving `queued` / `evaluating` rows for dispatch or turn adoption.
    pub fn run_startup_reconciliation(&self, now_epoch: i64) -> GatekeeperStartupReconciliation {
        if !self.is_gatekeeper_active() {
            let promoted = match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::error!(?err, "gatekeeper startup recovery: unavailable promotion failed");
                    return GatekeeperStartupReconciliation::default();
                }
            };
            self.notify_promoted(&promoted);
            return GatekeeperStartupReconciliation {
                promoted,
                surviving_queued: Vec::new(),
                surviving_evaluating: Vec::new(),
            };
        }

        let reconciliation = match self.work_db.reconcile_gatekeeper_events_on_startup(
            now_epoch,
            self.queued_deadline_secs,
            self.evaluation_deadline_secs,
        ) {
            Ok(reconciliation) => reconciliation,
            Err(err) => {
                tracing::error!(?err, "gatekeeper startup recovery: failed to reconcile active events");
                return GatekeeperStartupReconciliation::default();
            }
        };
        self.notify_promoted(&reconciliation.promoted);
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
    pub fn run_pass(&self, now_epoch: i64) -> usize {
        let promoted = if !self.is_gatekeeper_active() {
            match self.work_db.promote_all_active_gatekeeper_events_unavailable() {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::error!(?err, "gatekeeper timeout sweep: unavailable promotion failed");
                    return 0;
                }
            }
        } else {
            match self.work_db.promote_overdue_gatekeeper_events(
                now_epoch,
                self.queued_deadline_secs,
                self.evaluation_deadline_secs,
            ) {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::error!(?err, "gatekeeper timeout sweep: overdue promotion failed");
                    return 0;
                }
            }
        };
        self.notify_promoted(&promoted);
        promoted.len()
    }

    fn is_gatekeeper_active(&self) -> bool {
        self.feature_flags.is_enabled("background_coordinator") && (self.is_available)()
    }

    fn notify_promoted(&self, promoted: &[GatekeeperPromotionSummary]) {
        for summary in promoted {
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
                    pr_created_proposals_seam: false,
                    background_coordinator: true,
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

    #[test]
    fn timeout_sweep_promotes_overdue_queued_and_evaluating_events_to_open_cards() {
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
            .on_cancel(Arc::new(move |_| {
                cancels_cb.fetch_add(1, Ordering::SeqCst);
            }))
            .build();

        // Within queued deadline: remains queued & invisible on board.
        assert_eq!(sweep.run_pass(created_at + GATEKEEPER_QUEUED_DEADLINE_SECS - 1), 0);
        assert!(load_task(&db, &chore).operator_question.is_none());

        // Move into evaluating: past queued deadline (180s) does NOT time out evaluating (300s).
        db.mark_gatekeeper_event_evaluating(&event_id, Some("tok-1"))
            .unwrap()
            .unwrap();
        assert_eq!(sweep.run_pass(created_at + GATEKEEPER_QUEUED_DEADLINE_SECS + 10), 0);
        assert!(load_task(&db, &chore).operator_question.is_none());

        // At evaluation deadline (300s): atomically promotes to open card with provenance.
        assert_eq!(sweep.run_pass(created_at + GATEKEEPER_EVALUATION_DEADLINE_SECS), 1);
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

    #[test]
    fn disabling_flag_or_unavailable_coordinator_promotes_active_events_immediately() {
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
        assert_eq!(sweep.run_pass(0), 1);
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
        assert_eq!(sweep.run_pass(0), 1);
        let ev2_after = db.get_gatekeeper_event(&ev2).unwrap().unwrap();
        assert_eq!(
            ev2_after.disposition,
            Some(GatekeeperDisposition::PassthroughUnavailable)
        );
        assert!(load_task(&db, &chore2).operator_question.is_some());
    }

    #[test]
    fn startup_reconciliation_promotes_expired_and_retains_unexpired_events() {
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
            .build();
        let rec = sweep.run_startup_reconciliation(now);

        assert_eq!(rec.promoted.len(), 1);
        assert_eq!(rec.promoted[0].event_id, ev_old);
        assert_eq!(rec.surviving_queued.len(), 1);
        assert_eq!(rec.surviving_queued[0].id, ev_fresh);
        assert!(rec.surviving_evaluating.is_empty());

        assert!(load_task(&db, &chore_old).operator_question.is_some());
        assert!(load_task(&db, &chore_fresh).operator_question.is_none());
    }
}
