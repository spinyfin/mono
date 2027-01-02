//! Compact, engine-owned pending-work projection and negotiation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use boss_protocol::{ExecutionStatus, Task, TaskRuntime, TaskStatus, WorkTree};
use boss_protocol_client::v1::*;
use tonic::{Request, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor};
use crate::board_service::BoardWriteCaller;
use crate::flags::CLIENT_PENDING_WORK;

/// Negotiation is scoped to the authenticated device, and reset on restart.
#[derive(Clone, Default)]
pub(crate) struct PendingWorkClients(Arc<Mutex<HashSet<String>>>);

impl PendingWorkClients {
    pub(crate) fn record(&self, caller: &CallerIdentity, capabilities: &[String]) {
        if let CallerIdentity::RemotePairedDevice(device) = caller {
            let mut clients = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if capabilities
                .iter()
                .any(|c| c == boss_protocol_client::negotiate::PENDING_WORK_CAPABILITY)
            {
                clients.insert(device.device_id.clone());
            } else {
                clients.remove(&device.device_id);
            }
        }
    }

    pub(crate) async fn authorize<T: boss_protocol_client::Validate>(
        &self,
        auth: &ClientAuthInterceptor,
        request: &mut Request<T>,
    ) -> Result<BoardWriteCaller, Status> {
        let caller = auth.authorize_operator(request).map_err(|error| *error)?;
        let CallerIdentity::RemotePairedDevice(device) = &caller else {
            return Err(Status::permission_denied("A paired device is required."));
        };
        if !auth.flags.is_enabled(&CLIENT_PENDING_WORK) {
            return Err(Status::unimplemented("pending-work/1 is not available"));
        }
        if !self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&device.device_id)
        {
            return Err(Status::failed_precondition(
                "Negotiate pending-work/1 before using pending work.",
            ));
        }
        crate::session_service::touch_caller(&auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        Ok(BoardWriteCaller::PairedDevice {
            device_id: device.device_id.clone(),
        })
    }
}

pub fn waiting(status: &ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Queued | ExecutionStatus::Ready | ExecutionStatus::WaitingDependency
    )
}

pub fn start_outcome(status: &ExecutionStatus, new_request: bool) -> StartWorkOutcome {
    if waiting(status) {
        StartWorkOutcome::Queued
    } else if new_request && !status.is_terminal() {
        StartWorkOutcome::Started
    } else {
        StartWorkOutcome::AlreadyStarted
    }
}

/// The ordinary board's blocked-first, ordinal, creation, name ordering.
fn item_order(a: &Task, b: &Task) -> std::cmp::Ordering {
    (b.status == TaskStatus::Blocked)
        .cmp(&(a.status == TaskStatus::Blocked))
        .then_with(|| match (a.ordinal, b.ordinal) {
            (Some(a), Some(b)) if a != b => a.cmp(&b),
            _ => a
                .created_at
                .cmp(&b.created_at)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id)),
        })
}

pub fn pending_item(task: &Task, runtime: Option<&TaskRuntime>, pause: Option<&str>) -> PendingWorkItem {
    let queued = runtime.is_some_and(|r| r.execution_status.as_ref().is_some_and(waiting));
    let (state, reason) = if queued {
        (PendingWorkState::Queued, wait_reason(runtime, pause))
    } else if task.human_driven {
        (
            PendingWorkState::NeedsOwner,
            "Only a person can do this item.".to_owned(),
        )
    } else if task.is_parked() {
        (
            PendingWorkState::NeedsOwner,
            "Unpark this item before starting it.".to_owned(),
        )
    } else if let Some(summary) = task
        .blocked_status_summary
        .as_deref()
        .filter(|s| !s.blockers.is_empty())
    {
        (PendingWorkState::WaitingOnWork, summary.summary.clone())
    } else if let Some(blocker) = runtime.and_then(|r| r.dispatch_wait_blocker.as_deref()) {
        (
            PendingWorkState::WaitingOnWork,
            format!(
                "Waiting for {}.",
                blocker.title.as_deref().unwrap_or(&blocker.work_item_id)
            ),
        )
    } else if let Some(question) = &task.operator_question {
        (PendingWorkState::NeedsOwner, question.text.clone())
    } else if task.status == TaskStatus::Blocked {
        (
            PendingWorkState::NeedsOwner,
            task.blocked_status_summary
                .as_deref()
                .map(|s| s.summary.clone())
                .or_else(|| task.blocked_reason.clone())
                .unwrap_or_else(|| "This item needs the owner's attention.".to_owned()),
        )
    } else if let Some(reason) = pause {
        (PendingWorkState::NeedsOwner, format!("Dispatch is paused: {reason}"))
    } else if runtime.is_some_and(|r| r.dispatch_wait_reason.is_some())
        && task.autostart
        && !task.is_parked()
        && !task.deferred
    {
        (PendingWorkState::Queued, wait_reason(runtime, None))
    } else {
        (PendingWorkState::CanStart, String::new())
    };
    PendingWorkItem {
        id: task.id.clone(),
        short_id: task.short_id,
        title: task.name.clone(),
        kind: task.kind.to_string(),
        priority: task.priority.clone(),
        state: state.into(),
        reason,
        human_only: task.human_driven,
    }
}

pub fn wait_reason(runtime: Option<&TaskRuntime>, pause: Option<&str>) -> String {
    if let Some(reason) = pause {
        return format!("Dispatch is paused: {reason}");
    }
    runtime
        .and_then(|r| {
            r.queued_display
                .as_ref()
                .map(|d| d.text.clone())
                .or_else(|| r.dispatch_wait_label.clone())
        })
        .unwrap_or_else(|| "Waiting for the engine to dispatch this item.".to_owned())
}

/// Excludes any item whose work has begun, including a blocked previous run.
pub fn project(tree: &WorkTree, started: &HashSet<String>, pause: Option<&str>) -> ListPendingWorkResponse {
    let runtimes: HashMap<_, _> = tree
        .task_runtimes
        .iter()
        .map(|r| (r.work_item_id.as_str(), r))
        .collect();
    let mut tasks: Vec<_> = tree
        .tasks
        .iter()
        .chain(&tree.chores)
        .filter(|task| {
            !started.contains(&task.id)
                && task.pr_url.is_none()
                && task.parent_task_id.is_none()
                && matches!(task.status, TaskStatus::Todo | TaskStatus::Blocked | TaskStatus::Active)
                && (task.status != TaskStatus::Active
                    || runtimes
                        .get(task.id.as_str())
                        .is_some_and(|r| r.execution_status.as_ref().is_some_and(waiting)))
                && !runtimes.get(task.id.as_str()).is_some_and(|r| {
                    r.current_run_id.is_some()
                        || r.execution_status
                            .as_ref()
                            .is_some_and(|s| !waiting(s) && !s.is_terminal())
                })
        })
        .collect();
    tasks.sort_by(|a, b| item_order(a, b));
    let mut projects: Vec<_> = tree.projects.iter().collect();
    projects.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut groups = Vec::new();
    for project in projects.into_iter().map(Some).chain(std::iter::once(None)) {
        let project_id = project.map(|p| p.id.as_str());
        let items: Vec<_> = tasks
            .iter()
            .filter(|t| t.project_id.as_deref() == project_id)
            .map(|t| pending_item(t, runtimes.get(t.id.as_str()).copied(), pause))
            .collect();
        if items.is_empty() {
            continue;
        }
        groups.push(PendingWorkGroup {
            project_id: project_id.map(str::to_owned),
            name: project.map_or_else(|| "No project".to_owned(), |p| p.name.clone()),
            short_id: project.and_then(|p| p.short_id),
            can_start_count: items
                .iter()
                .filter(|i| i.state == i32::from(PendingWorkState::CanStart))
                .count() as u32,
            items,
        });
    }
    ListPendingWorkResponse { groups }
}

#[cfg(test)]
mod tests;
