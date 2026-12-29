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

    /// Fresh native background-task verdict when the driver supports task
    /// scanning and a recent observation exists. `None` means indeterminate so
    /// completion recovery does not treat missing evidence as zero descendants.
    fn native_background_task_running(&self, run_id: &str, now: i64) -> Option<bool> {
        self.evidence(run_id, now).map(|e| e.background_running)
    }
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
    /// feeds the existing recurring completion-nudge checks. `None` means
    /// indeterminate (flag off, no observation, stale observation, a driver
    /// without task scanning, or an open operator question). An open question
    /// is not evidence that native background work is absent.
    pub fn has_native_background_work(&self, run_id: &str, now: i64) -> Option<bool> {
        let source = self.parked_activity_source()?;
        let evidence = source.evidence(run_id, now)?;
        if evidence.open_question {
            return None;
        }
        source.native_background_task_running(run_id, now)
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
        // An unfinished run with no outstanding work remains eligible for
        // completion's normal idle nudge/backstop.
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
        assert_eq!(
            registry.has_native_background_work("run", 0),
            None,
            "an open question must not report zero native descendants"
        );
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

    #[test]
    fn resumed_expired_wait_then_native_park_exit_returns_to_idle() {
        use crate::DeclaredWaitIdentity;
        struct WaitAndNative {
            wait: Mutex<DeclaredWait>,
            identity: Mutex<Option<DeclaredWaitIdentity>>,
            bg: Mutex<bool>,
        }
        impl ParkedActivitySource for WaitAndNative {
            fn evidence(&self, _: &str, _: i64) -> Option<ParkedActivityEvidence> {
                Some(ParkedActivityEvidence {
                    background_running: *self.bg.lock().unwrap(),
                    open_question: false,
                })
            }
        }
        impl DeclaredWaitSource for WaitAndNative {
            fn declared_wait(&self, _: &str, _: i64) -> DeclaredWait {
                *self.wait.lock().unwrap()
            }
            fn wait_identity(&self, _: &str) -> Option<DeclaredWaitIdentity> {
                *self.identity.lock().unwrap()
            }
        }
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "opus", 42, None);
        let source = Arc::new(WaitAndNative {
            wait: Mutex::new(DeclaredWait::Lapsed),
            identity: Mutex::new(Some(DeclaredWaitIdentity {
                generation: 1,
                declared_at_epoch: 1,
                expires_at_epoch: 2,
                declared_after_seq: Some(1),
            })),
            bg: Mutex::new(false),
        });
        registry.set_wait_source(source.clone());
        registry.set_parked_activity_source(source.clone());
        // Park on the lapsed wait, then resume past it so it is consumed.
        registry.apply_sequenced_event(
            1,
            Some(2),
            &WorkerEvent::Stop {
                session_id: "s".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitOverdue);
        registry.apply_sequenced_event(
            1,
            Some(3),
            &WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "resumed".into(),
            },
        );
        // Clear wait (already consumed) and park on a native background command.
        *source.wait.lock().unwrap() = DeclaredWait::None;
        *source.bg.lock().unwrap() = true;
        registry.apply_sequenced_event(
            1,
            Some(4),
            &WorkerEvent::Stop {
                session_id: "s".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
        // Even if the wait source reports the old lapsed wait again, the
        // consumed flag must survive the native-only park.
        *source.wait.lock().unwrap() = DeclaredWait::Lapsed;
        *source.bg.lock().unwrap() = false;
        registry.reconcile_declared_waits(10);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Idle);
    }

    #[test]
    fn native_only_park_then_new_wait_expiring_before_stop_is_overdue() {
        use crate::DeclaredWaitIdentity;
        struct WaitAndNative {
            wait: Mutex<DeclaredWait>,
            identity: Mutex<Option<DeclaredWaitIdentity>>,
            bg: Mutex<bool>,
        }
        impl ParkedActivitySource for WaitAndNative {
            fn evidence(&self, _: &str, _: i64) -> Option<ParkedActivityEvidence> {
                Some(ParkedActivityEvidence {
                    background_running: *self.bg.lock().unwrap(),
                    open_question: false,
                })
            }
        }
        impl DeclaredWaitSource for WaitAndNative {
            fn declared_wait(&self, _: &str, _: i64) -> DeclaredWait {
                *self.wait.lock().unwrap()
            }
            fn wait_identity(&self, _: &str) -> Option<DeclaredWaitIdentity> {
                *self.identity.lock().unwrap()
            }
        }
        let registry = LiveWorkerStateRegistry::new();
        registry.register_spawn(1, "run", "opus", 42, None);
        let source = Arc::new(WaitAndNative {
            wait: Mutex::new(DeclaredWait::None),
            identity: Mutex::new(None),
            bg: Mutex::new(true),
        });
        registry.set_wait_source(source.clone());
        registry.set_parked_activity_source(source.clone());
        // Native-only park with no declared wait.
        registry.apply_sequenced_event(
            1,
            Some(1),
            &WorkerEvent::Stop {
                session_id: "s".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
        // Background command exits; a new wait is declared and expires before Stop.
        *source.bg.lock().unwrap() = false;
        *source.wait.lock().unwrap() = DeclaredWait::Lapsed;
        *source.identity.lock().unwrap() = Some(DeclaredWaitIdentity {
            generation: 1,
            declared_at_epoch: 5,
            expires_at_epoch: 6,
            declared_after_seq: Some(2),
        });
        registry.apply_sequenced_event(
            1,
            Some(3),
            &WorkerEvent::Stop {
                session_id: "s".into(),
                stop_hook_active: false,
                stop_reason: StopReason::Completed,
            },
        );
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitOverdue);
    }

    #[test]
    fn approved_permission_prompt_clears_on_matching_post_tool_use() {
        let (registry, source) = fixture();
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(1),
                ..Default::default()
            },
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo ok"}),
            },
            Some("call-1"),
            None,
        );
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(2),
                ..Default::default()
            },
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo parallel"}),
            },
            Some("call-2"),
            None,
        );
        // Permission prompt raised while call-2 is newest.
        registry.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        // Completing the other parallel call keeps the prompt pending.
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(3),
                ..Default::default()
            },
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo ok"}),
                tool_response: serde_json::json!({"stdout": "ok"}),
            },
            Some("call-1"),
            None,
        );
        assert!(registry.has_blocking_prompt(1));
        // Completing the prompted call clears the prompt.
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(4),
                ..Default::default()
            },
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo parallel"}),
                tool_response: serde_json::json!({"stdout": "parallel"}),
            },
            Some("call-2"),
            None,
        );
        assert!(!registry.has_blocking_prompt(1));
        stop(&registry);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::Idle);

        // With a background command running, Stop after approval shows WaitingOnWork.
        source.0.lock().unwrap().as_mut().unwrap().background_running = true;
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(5),
                ..Default::default()
            },
            &WorkerEvent::PreToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo bg"}),
            },
            Some("call-3"),
            None,
        );
        registry.apply_event(
            1,
            &WorkerEvent::Notification {
                session_id: "s".into(),
                message: "Claude needs your permission to use Bash".into(),
            },
        );
        registry.apply_tool_hook_event(
            1,
            crate::HookOrigin {
                ingress_seq: Some(6),
                ..Default::default()
            },
            &WorkerEvent::PostToolUse {
                session_id: "s".into(),
                tool_name: "Bash".into(),
                tool_input: serde_json::json!({"command": "echo bg"}),
                tool_response: serde_json::json!({"stdout": "ok"}),
            },
            Some("call-3"),
            None,
        );
        stop(&registry);
        assert_eq!(registry.get(1).unwrap().activity, WorkerActivity::WaitingOnWork);
    }
}
