//! Evidence for a parked worker, independent of the prose ending its turn.

use std::{collections::HashMap, sync::Arc};

use boss_protocol::WorkerActivity;

use super::declared_wait::DeclaredWait;
use super::{LiveWorkerStateRegistry, SlotMeta};

#[derive(Clone, Copy, Debug, Default)]
pub struct ParkedActivityEvidence {
    pub background_running: bool,
    pub open_question: bool,
}

/// `None` restores the legacy classifier when the runtime kill switch is off.
/// Implementations must not call back into the live-state registry.
pub trait ParkedActivitySource: Send + Sync {
    fn evidence(&self, run_id: &str, now: i64) -> Option<ParkedActivityEvidence>;
}

impl LiveWorkerStateRegistry {
    pub fn set_parked_activity_source(&self, source: Arc<dyn ParkedActivitySource>) {
        *self
            .collaborators
            .parked_activity
            .lock()
            .expect("activity source poisoned") = Some(source);
    }

    pub(super) fn parked_activity_source(&self) -> Option<Arc<dyn ParkedActivitySource>> {
        self.collaborators
            .parked_activity
            .lock()
            .expect("activity source poisoned")
            .clone()
    }

    pub(super) fn parked_evidence(&self, now: i64) -> HashMap<String, Option<ParkedActivityEvidence>> {
        let source = self.parked_activity_source();
        self.snapshot()
            .into_iter()
            .map(|state| {
                let observed = source.as_ref().and_then(|source| source.evidence(&state.run_id, now));
                (state.run_id, observed)
            })
            .collect()
    }

    /// The same bounded native-task evidence used by the parked activity also
    /// feeds the existing recurring completion-nudge checks.
    pub fn has_native_background_work(&self, run_id: &str, now: i64) -> Option<bool> {
        self.parked_activity_source()?
            .evidence(run_id, now)
            .map(|e| e.background_running && !e.open_question)
    }
}

pub(super) fn classify(meta: &SlotMeta, wait: DeclaredWait) -> Option<WorkerActivity> {
    let evidence = meta.parked_activity?;
    Some(if meta.blocking_prompt_pending || evidence.open_question {
        WorkerActivity::WaitingForInput
    } else if evidence.background_running || wait == DeclaredWait::Live {
        WorkerActivity::WaitingOnWork
    } else if wait == DeclaredWait::Lapsed {
        WorkerActivity::WaitOverdue
    } else {
        // An unfinished run with no outstanding work belongs to completion's
        // normal idle nudge/backstop, not to the operator.
        WorkerActivity::Idle
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeclaredWaitSource, overlay_activity_subtitle};
    use boss_protocol::{StopReason, WorkerEvent};
    use std::sync::Mutex;

    struct Evidence(Mutex<Option<ParkedActivityEvidence>>);
    impl ParkedActivitySource for Evidence {
        fn evidence(&self, _: &str, _: i64) -> Option<ParkedActivityEvidence> {
            *self.0.lock().unwrap()
        }
    }
    impl DeclaredWaitSource for Evidence {
        fn declared_wait(&self, _: &str, _: i64) -> DeclaredWait {
            DeclaredWait::None
        }
    }

    fn fixture() -> (LiveWorkerStateRegistry, Arc<Evidence>) {
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "opus", 42, None);
        let evidence = Arc::new(Evidence(Mutex::new(Some(ParkedActivityEvidence::default()))));
        registry.set_wait_source(evidence.clone());
        registry.set_parked_activity_source(evidence.clone());
        (registry, evidence)
    }

    fn stop(registry: &LiveWorkerStateRegistry) {
        registry.apply_event(
            1,
            &WorkerEvent::Stop {
                session_id: "s".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
    }

    #[test]
    fn background_command_waits_then_returns_to_idle_without_a_wakeup() {
        let (registry, source) = fixture();
        source.0.lock().unwrap().as_mut().unwrap().background_running = true;
        stop(&registry);
        registry.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude is waiting for your input".into(),
            },
        );
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
        assert_eq!(registry.has_native_background_work("run", 0), Some(true));
        let progress = registry.semantic_progress_for_slot(1).unwrap().progress_at;
        source.0.lock().unwrap().as_mut().unwrap().background_running = false;
        assert_eq!(
            registry.reconcile_declared_waits(1),
            vec![(1, WorkerActivity::WaitingOnWork, WorkerActivity::Idle)]
        );
        assert_eq!(registry.has_native_background_work("run", 1), Some(false));
        assert_eq!(
            registry.semantic_progress_for_slot(1).unwrap().progress_at,
            progress,
            "reclassification must not renew the stall detector clock"
        );
        assert_eq!(
            overlay_activity_subtitle(WorkerActivity::Idle, Some(crate::WAITING_ON_WORK_LITERAL)),
            None
        );
    }

    #[test]
    fn question_and_permission_take_priority_over_a_background_command() {
        let (registry, source) = fixture();
        *source.0.lock().unwrap() = Some(ParkedActivityEvidence {
            background_running: true,
            open_question: true,
        });
        stop(&registry);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
        assert!(
            registry.has_blocking_prompt(1),
            "snapshot wait overlays must preserve an open question"
        );
        source.0.lock().unwrap().as_mut().unwrap().open_question = false;
        registry.reconcile_declared_waits(1);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
        registry.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        stop(&registry);
        registry.reconcile_declared_waits(2);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    }

    #[test]
    fn empty_turn_is_idle_and_disabling_the_flag_restores_legacy_behavior() {
        let (registry, source) = fixture();
        stop(&registry);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Idle);
        *source.0.lock().unwrap() = None;
        stop(&registry);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    }
    #[test]
    fn silent_start_is_not_proof_that_a_person_is_needed() {
        let (registry, source) = fixture();
        let now = boss_engine_utils::epoch_time::now_epoch_secs() + 60;
        assert!(registry.mark_stalled_spawns(now, 30).is_empty());
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Spawning);
        *source.0.lock().unwrap() = None;
        assert_eq!(registry.mark_stalled_spawns(now, 30), vec![1]);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingForInput);
    }
    #[test]
    fn late_idle_notification_preserves_native_work_but_cannot_rewind_a_resumed_turn() {
        let (registry, source) = fixture();
        source.0.lock().unwrap().as_mut().unwrap().background_running = true;
        let stop = WorkerEvent::Stop {
            session_id: "s".into(),
            stop_hook_active: false,
            stop_reason: StopReason::Completed,
        };
        let idle = WorkerEvent::Notification {
            session_id: "s".into(),
            message: "Claude is waiting for your input".into(),
        };
        registry.apply_sequenced_event(1, Some(2), &stop);
        registry.apply_sequenced_event(1, Some(1), &idle);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
        registry.apply_sequenced_event(
            1,
            Some(4),
            &WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "continue".into(),
            },
        );
        registry.apply_sequenced_event(1, Some(3), &stop);
        registry.reconcile_declared_waits(1);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Working);
    }
}
