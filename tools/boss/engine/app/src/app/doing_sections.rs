//! Board membership travels with the live snapshot so spawn, stop, adoption
//! and slot release all update the board without a second database refresh.

use std::collections::BTreeMap;
use std::sync::Arc;

use boss_protocol::{DoingSection, ExecutionKind, FrontendEvent, LiveWorkerState, QueuedDispatch, WorkExecution};

use super::ServerState;
use super::live_worker_board_projection::{DoingSectionInputs, LiveWorkerBoardProjection};
use super::queued_dispatch::{DispatchGate, classify_queued_dispatch};
use super::republish_coalescer::ReopenOnDrop;

impl ServerState {
    /// Reads the in-memory projection; the database is touched only when a
    /// write has invalidated one of the snapshot's inputs.
    pub(super) fn live_worker_board_snapshot(&self) -> FrontendEvent {
        self.live_worker_board_snapshot_with(&self.live_worker_board_projection)
    }

    /// Build a snapshot from `projection`. Production uses the engine-owned
    /// projection; the budget test passes a fresh one to measure the
    /// uncached input cost.
    pub(super) fn live_worker_board_snapshot_with(&self, projection: &LiveWorkerBoardProjection) -> FrontendEvent {
        let mut states = self.live_worker_states_snapshot();
        let enrol_kiro = self
            .feature_flags
            .is_enabled(boss_feature_flags::KIRO_EXPERIMENT_ENROLMENT_FLAG);
        let inputs = projection.inputs_for(&self.work_db, &states, enrol_kiro);
        if let Some(experiments) = &inputs.experiments {
            for state in &mut states {
                state.experiments = experiments
                    .get(state.execution_id.as_deref().unwrap_or(&state.run_id))
                    .cloned()
                    .unwrap_or_default();
            }
        }
        let doing_sections = classify_doing_sections(&inputs.doing, &states);
        let queued_dispatch = self.published_queued_dispatch.lock().unwrap().clone();
        FrontendEvent::WorkerLiveStatesList {
            sequence: 0,
            states,
            doing_sections,
            queued_dispatch,
        }
    }

    /// Recompute the dispatcher's order for queued cards and store it as the
    /// order the board snapshot serves. Returns whether it moved.
    ///
    /// While the drain holds a row `claimed` the row is in neither the ready
    /// nor the pending listing, so an order computed then would omit a card
    /// that is about to return to the queue. Such a computation is discarded
    /// and the stored order left alone; [`Self::republish_queued_dispatch_if_changed`]
    /// retries once the claim resolves.
    pub(super) fn refresh_queued_dispatch(&self) -> bool {
        // Invalidations spawn one refresh each; without this, a slow refresh
        // that read the queue before a write could store after a fast one that
        // read it after, and broadcast the stale order.
        let _serialized = self.background.queued_dispatch_refresh.lock().unwrap();
        if self.has_claimed_dispatch() {
            return false;
        }
        let fresh = self.queued_dispatch_snapshot();
        if self.has_claimed_dispatch() {
            return false;
        }
        let mut published = self.published_queued_dispatch.lock().unwrap();
        if *published == fresh {
            return false;
        }
        *published = fresh;
        true
    }

    /// Whether any execution is mid-claim by the dispatcher. A failed read
    /// counts as claimed: the stored order is kept rather than replaced by one
    /// computed on a database that is not answering.
    pub(super) fn has_claimed_dispatch(&self) -> bool {
        self.work_db
            .connect()
            .and_then(|conn| {
                let mut stmt =
                    conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM work_executions WHERE status = 'claimed')")?;
                stmt.query_row([], |row| row.get::<_, bool>(0)).map_err(Into::into)
            })
            .unwrap_or(true)
    }

    /// Coalesce fire-and-forget invalidation bursts onto a single in-flight
    /// queued-dispatch refresh plus at most one trailing pass when another
    /// invalidation arrives mid-refresh. Prevents dozens of spawned async tasks
    /// from piling up on `queued_dispatch_refresh` on Tokio worker threads.
    pub(super) fn schedule_queued_dispatch_republish(self: &Arc<Self>) {
        // Resolve the runtime before committing to RUNNING so a missing
        // runtime cannot strand the state.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !self.background.queued_dispatch_coalesce_state.request() {
            return;
        }

        // Armed before the spawn so a task dropped before its first poll
        // (runtime shutdown with the task still queued) still reopens it.
        let weak = Arc::downgrade(self);
        let mut reopen = ReopenOnDrop::armed(weak.clone(), |s: &ServerState| {
            &s.background.queued_dispatch_coalesce_state
        });
        handle.spawn(async move {
            loop {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.republish_queued_dispatch_if_changed().await;
                if !state.background.queued_dispatch_coalesce_state.finish_pass() {
                    reopen.disarm();
                    return;
                }
            }
        });
    }

    /// Refresh the stored order and re-push the board snapshot when it moved.
    /// Invalidations, direct mutations and pause transitions reorder the ready
    /// queue without touching any worker slot, which is the only other thing
    /// that re-pushes the snapshot. Also arms a wakeup for the next backoff
    /// deadline, since a row joins the order when its time passes with no
    /// write to announce it, and a retry while a claim is outstanding, since
    /// releasing a claim announces nothing.
    pub(super) async fn republish_queued_dispatch_if_changed(self: &Arc<Self>) {
        if self.refresh_queued_dispatch() {
            self.broadcast_live_worker_states().await;
        }
        if self.has_claimed_dispatch() {
            self.schedule_queued_dispatch_retry();
        }
        self.schedule_queued_dispatch_wakeup();
    }

    fn schedule_queued_dispatch_retry(self: &Arc<Self>) {
        if self
            .background
            .queued_dispatch_retry_pending
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Some(state) = weak.upgrade() {
                state
                    .background
                    .queued_dispatch_retry_pending
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                state.schedule_queued_dispatch_republish();
            }
        });
    }

    /// Ask for [`Self::republish_queued_dispatch_if_changed`] on a spawned
    /// task. For mutation paths that only hold a `&ServerState`.
    pub(super) fn notify_queued_dispatch_may_have_changed(&self) {
        if let Some(notify) = self.background.queued_dispatch_changed.get() {
            notify();
        }
    }

    fn schedule_queued_dispatch_wakeup(self: &Arc<Self>) {
        let Ok(Some(deadline)) = self.work_db.next_ready_dispatch_deadline() else {
            return;
        };
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        {
            let mut scheduled = self.background.queued_dispatch_wakeup_at.lock().unwrap();
            if scheduled.is_some_and(|at| at > now && at <= deadline) {
                return;
            }
            *scheduled = Some(deadline);
        }
        let weak = Arc::downgrade(self);
        let delay = std::time::Duration::from_secs((deadline - now).max(0) as u64 + 1);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(state) = weak.upgrade() {
                state.schedule_queued_dispatch_republish();
            }
        });
    }

    /// The dispatcher's current order for queued cards, under the pause state
    /// the scheduler would see right now.
    pub(super) fn queued_dispatch_snapshot(&self) -> BTreeMap<String, QueuedDispatch> {
        let coordinator = &self.execution_coordinator;
        let pause = coordinator.dispatch_pause();
        let focus = coordinator.dispatch_focus();
        let pool_of = |execution: &WorkExecution| coordinator.dispatch_pool_for(execution);
        let chain_blocked = |execution: &WorkExecution| coordinator.is_chain_blocked(execution);
        let gate = DispatchGate {
            pause: pause.as_ref(),
            automation_paused: coordinator.is_automation_paused(),
            focus: &focus,
            pool_of: &pool_of,
            chain_blocked: &chain_blocked,
        };
        classify_queued_dispatch(&self.work_db, &gate)
    }
}

/// Every Doing card has exactly one section. A nonterminal slot is live even
/// while spawning, idle between turns, held, or awaiting input. Execution/run
/// status alone is not liveness: bookkeeping can finish before a worker exits.
/// Live implementation wins over simultaneous review. A revision held in Doing
/// while the automated review of its pushed commit is running (reviewers,
/// consolidation or verdict apply) is Reviewing even though its own worker has
/// finished and the reviewers are bound to the PR's chain root: agents are
/// working on it. All remaining cards are Queued, regardless of execution
/// status or dispatch wait reason (pause, capacity, dependency, deadline,
/// retry, between runs, or an operator question).
/// The sparse map's absent-key default is part of the wire contract.
pub(super) fn classify_doing_sections(
    inputs: &DoingSectionInputs,
    states: &[LiveWorkerState],
) -> BTreeMap<String, DoingSection> {
    let mut sections = BTreeMap::new();
    for state in states.iter().filter(|state| !state.activity.is_terminal()) {
        // Adopted review-guide workers may have no binding: their execution
        // targets a source comparison, not a task. Reuse the durable owner
        // resolution used for attention/audit instead of guessing in Swift.
        let execution = if state.work_item_id.is_none() || state.kind.is_none() {
            inputs
                .execution_identities
                .get(&state.run_id)
                .and_then(|identity| identity.as_ref())
        } else {
            None
        };
        let Some(item_id) = state
            .work_item_id
            .as_deref()
            .or_else(|| execution.map(|identity| identity.work_item_id.as_str()))
        else {
            continue;
        };
        let kind = state
            .kind
            .as_deref()
            .and_then(|kind| kind.parse().ok())
            .or_else(|| execution.map(|identity| identity.kind.clone()));
        let section = section_for_live_kind(kind.as_ref());
        let owner = inputs
            .owners
            .get(item_id)
            .cloned()
            .unwrap_or_else(|| item_id.to_owned());
        sections
            .entry(owner)
            .and_modify(|current| {
                if section == DoingSection::Coding {
                    *current = section;
                }
            })
            .or_insert(section);
    }
    for revision in inputs.ai_review_revisions.iter() {
        sections.entry(revision.clone()).or_insert(DoingSection::Reviewing);
    }
    sections
}

fn section_for_live_kind(kind: Option<&ExecutionKind>) -> DoingSection {
    match kind {
        Some(ExecutionKind::PrReview | ExecutionKind::PrReviewGuide) => DoingSection::Reviewing,
        // Coding includes all non-review work on an item, including design,
        // investigation, automation triage, answering and progression (an
        // administrative agent is still an agent working the item). An untyped live
        // worker also stays visibly active rather than falsely claiming a wait.
        Some(
            ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::CiRemediation
            | ExecutionKind::ConflictResolution
            | ExecutionKind::ProductDesign
            | ExecutionKind::ProjectDesign
            | ExecutionKind::AutomationTriage
            | ExecutionKind::AnswerAgent
            | ExecutionKind::Progression,
        )
        | None => DoingSection::Coding,
    }
}

#[cfg(test)]
#[path = "doing_sections_tests.rs"]
mod tests;
