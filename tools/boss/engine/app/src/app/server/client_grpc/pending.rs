//! Phone adapter to the board read model and ordinary owner start path.
use super::*;
use boss_client_grpc::{ListPendingWorkResponse, StartWorkItemResponse, StartWorkOutcome, pending_work};
use boss_protocol::WorkExecution;

fn storage_error(error: impl std::fmt::Display) -> Box<boss_client_grpc::Status> {
    tracing::error!(%error, "pending work storage failed");
    Box::new(boss_client_grpc::Status::internal("Pending work could not be loaded."))
}

impl AppBoardRuntime {
    fn check_pending_enabled(&self) -> Result<(), Box<boss_client_grpc::Status>> {
        if self
            .state
            .feature_flags
            .is_enabled(&boss_client_grpc::flags::CLIENT_PENDING_WORK)
        {
            Ok(())
        } else {
            Err(Box::new(boss_client_grpc::Status::unimplemented(
                "pending-work/1 is not available",
            )))
        }
    }

    pub(super) async fn pending_work(
        &self,
        product_id: &str,
    ) -> Result<ListPendingWorkResponse, Box<boss_client_grpc::Status>> {
        self.check_pending_enabled()?;
        let runtime = self.clone();
        let product_id = product_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let loaded = runtime.load_tree(&product_id)?;
            let (_, tree) = loaded.value.as_ref().map_err(storage_error)?;
            let started = runtime
                .state
                .work_db
                .started_task_ids(&product_id)
                .map_err(storage_error)?;
            Ok(pending_work::project(
                tree,
                &started,
                runtime.state.execution_coordinator.dispatch_paused_reason().as_deref(),
            ))
        })
        .await
        .map_err(storage_error)?
    }

    pub(super) async fn start_pending_work(
        &self,
        caller: BoardWriteCaller,
        id: &str,
    ) -> Result<StartWorkItemResponse, Box<boss_client_grpc::Status>> {
        self.check_pending_enabled()?;
        let BoardWriteCaller::PairedDevice { device_id } = caller else {
            return Err(Box::new(boss_client_grpc::Status::permission_denied(
                "A paired device is required.",
            )));
        };
        let item = self
            .state
            .work_db
            .get_work_item(id)
            .map_err(|_| Box::new(boss_client_grpc::Status::not_found("Work item not found.")))?;
        let task = match item {
            WorkItem::Task(task) | WorkItem::Chore(task) => task,
            _ => return Ok(refused("Only individual work items can be started.")),
        };
        let history = self.state.work_db.list_executions(Some(id)).map_err(storage_error)?;
        if let Some(execution) = history
            .iter()
            .rev()
            .find(|e| e.work_item_id == id && pending_work::waiting(&e.status))
        {
            return Ok(self.start_result(execution, false));
        }
        if let Some(execution) = history.iter().rev().find(|e| {
            e.work_item_id == id
                && (e.started_at.is_some() || (!pending_work::waiting(&e.status) && !e.status.is_terminal()))
        }) {
            return Ok(StartWorkItemResponse {
                outcome: StartWorkOutcome::AlreadyStarted.into(),
                reason: "This item has already started.".to_owned(),
                execution_id: Some(execution.id.clone()),
            });
        }
        if task.human_driven {
            return Ok(refused("Only a person can do this item."));
        }
        if task.parent_task_id.is_some()
            || task.pr_url.is_some()
            || !matches!(task.status, TaskStatus::Todo | TaskStatus::Blocked)
        {
            return Ok(refused("This item is no longer pending work."));
        }
        if task.operator_question.is_some() {
            return Ok(refused("Answer the owner's question before starting this item."));
        }
        if let Some(reason) = self.state.execution_coordinator.dispatch_paused_reason() {
            return Ok(refused(&format!("Dispatch is paused: {reason}")));
        }
        // The shared transactional path reuses a queued/claimed execution
        // under concurrent starts. There is no await between its commit and
        // the scheduler kick, so a dropped phone cannot lose that kick.
        let input = RequestExecutionInput::builder()
            .work_item_id(id)
            .never_restart(true)
            .explicit_start(true)
            .audit_actor("human")
            .audit_basis(format!("client_grpc:start_work_item device={device_id}"))
            .build();
        match crate::app::executions::request_owner_execution(&self.state, input) {
            Ok(execution) => {
                self.state.execution_coordinator.kick();
                Ok(self.start_result(&execution, true))
            }
            Err(error) => Ok(refused(&error.to_string())),
        }
    }

    fn start_result(&self, execution: &WorkExecution, new_request: bool) -> StartWorkItemResponse {
        if pending_work::waiting(&execution.status) {
            let runtime = self.state.work_db.get_task_runtime(&execution.work_item_id).ok();
            let reason = pending_work::wait_reason(
                runtime.as_ref(),
                self.state.execution_coordinator.dispatch_paused_reason().as_deref(),
            );
            StartWorkItemResponse {
                outcome: StartWorkOutcome::Queued.into(),
                reason,
                execution_id: Some(execution.id.clone()),
            }
        } else {
            StartWorkItemResponse {
                outcome: pending_work::start_outcome(&execution.status, new_request).into(),
                reason: String::new(),
                execution_id: Some(execution.id.clone()),
            }
        }
    }
}

fn refused(reason: &str) -> StartWorkItemResponse {
    StartWorkItemResponse {
        outcome: StartWorkOutcome::Refused.into(),
        reason: reason.to_owned(),
        execution_id: None,
    }
}
