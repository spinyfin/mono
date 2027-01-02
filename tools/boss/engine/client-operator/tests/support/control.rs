//! Deterministic control outcomes for transport parity tests.
use boss_protocol::{ExecutionKind, ExecutionStatus, FrontendEvent as E, FrontendRequest as R, WorkExecution};

pub fn execution(id: &str, work_item_id: &str, status: ExecutionStatus) -> WorkExecution {
    WorkExecution::builder()
        .id(id)
        .work_item_id(work_item_id)
        .kind(ExecutionKind::TaskImplementation)
        .status(status)
        .repo_remote_url("git@example.com:example/repo.git")
        .created_at("1800000000")
        .build()
}

pub fn reply(request: &R) -> Option<E> {
    let event = match request {
        R::RequestExecution { input } => E::ExecutionRequested {
            execution: execution("exec_control", &input.work_item_id, ExecutionStatus::Queued),
        },
        R::CancelExecution { execution_id, .. } => E::ExecutionCancelled {
            execution: execution(execution_id, "task_control", ExecutionStatus::Cancelled),
        },
        R::ClearPredecessor { work_item_id, .. } => E::PredecessorCleared {
            message: format!("cleared {work_item_id}"),
        },
        R::StopRun { run_id } => E::RunStopped { run_id: run_id.clone() },
        R::HoldRun { run_id, reason } => E::RunHeld {
            run_id: run_id.clone(),
            reason: reason.clone(),
        },
        R::ReleaseHoldRun { run_id } => E::RunHoldReleased { run_id: run_id.clone() },
        R::ReapRun { run_id } => E::RunReaped {
            run_id: run_id.clone(),
            execution: execution(run_id, "task_control", ExecutionStatus::Failed),
        },
        R::FocusWorkerPane { run_id } => E::WorkerPaneFocused {
            run_id: run_id.clone(),
            slot_id: 1,
        },
        R::SendInputToWorker { text, .. } if text == "refuse" => E::WorkError {
            message: "delivery refused".into(),
        },
        R::SendInputToWorker { run_id, .. } => E::WorkerInputSent {
            run_id: run_id.clone(),
            slot_id: 1,
            probe_id: Some("probe-control".into()),
        },
        R::InterruptWorkerPane { run_id } => E::WorkerPaneInterrupted {
            run_id: run_id.clone(),
            slot_id: 1,
        },
        R::RetirePane { slot_id } => E::PaneRetired { slot_id: *slot_id },
        R::ProbeRun {
            run_id,
            urgent,
            interrupt,
            text,
        } => {
            if text == "refuse" {
                E::ProbeRefused {
                    run_id: run_id.clone(),
                    reason: "run is not live".into(),
                }
            } else if *interrupt {
                E::ProbeDelivered {
                    run_id: run_id.clone(),
                    probe_id: "probe-control".into(),
                    urgent: *urgent,
                    state: if text == "fail" {
                        boss_protocol::ProbeDeliveryState::InterruptFailed
                    } else {
                        boss_protocol::ProbeDeliveryState::Consumed
                    },
                    interrupt: boss_protocol::ProbeInterruptOutcome::Interrupted,
                    interrupt_attempts: 2,
                    detail: Some("settled delivery".into()),
                }
            } else {
                E::ProbeQueued {
                    run_id: run_id.clone(),
                    probe_id: "probe-control".into(),
                    urgent: *urgent,
                    expected_delivery: Some(boss_protocol::ProbeDeliveryExpectation::NextToolBoundary),
                }
            }
        }
        R::RevealWorkItem { id } if id == "ambiguous" => E::WorkItemRevealAmbiguous {
            selector: id.clone(),
            message: "choose a work item".into(),
            candidates: vec![boss_protocol::WorkItemRevealChoice {
                id: "task_control".into(),
                name: "Control".into(),
                product_name: "Boss".into(),
                product_slug: "boss".into(),
                status: "ready".into(),
            }],
        },
        R::RevealWorkItem { id } => E::WorkItemRevealed { id: id.clone() },
        R::OpenDocument { path } => E::DocumentOpened { path: path.clone() },
        R::ListExecutions { work_item_id, .. } => E::ExecutionsList {
            work_item_id: work_item_id.clone(),
            executions: vec![execution(
                "exec_control",
                work_item_id.as_deref().unwrap_or("task_control"),
                ExecutionStatus::Ready,
            )],
        },
        R::GetExecution { id } if id.starts_with("exec_control") => {
            let status = match id.as_str() {
                "exec_control_failed" => ExecutionStatus::Failed,
                "exec_control_ready" => ExecutionStatus::Ready,
                "exec_control_missing" => {
                    return Some(E::WorkError {
                        message: "unknown execution".into(),
                    });
                }
                _ => ExecutionStatus::Running,
            };
            E::ExecutionResult {
                execution: execution(id, "task_control", status),
            }
        }
        _ => return None,
    };
    Some(event)
}
