//! Thin `RunbookRuntime` adapter backed by `WorkDb` and `design_docs`.
//! Check execution and step actions plug in through `runbook-checks` and
//! `StepActionExecutor` once their credentials/runners are wired.

use super::*;
use boss_client_grpc::{
    ClientMarkUnverifiableStepDoneRequest, ClientMarkUnverifiableStepDoneResponse,
    ClientRecordLocalSigningCheckResponse, ClientRunCheckRequest, ClientRunCheckResponse, RunbookCaller, RunbookChange,
    RunbookRuntime, RunbookSnapshotState, Status, build_runbook_snapshot_from_markdown, proto_step_state,
};
use boss_engine_storage_values::runbook::LocalSigningFacts;

const RUNBOOK_CHANGE_CHANNEL_CAPACITY: usize = 256;

#[derive(Clone)]
pub(super) struct AppRunbookRuntime {
    state: Arc<ServerState>,
    changes_tx: tokio::sync::broadcast::Sender<RunbookChange>,
}

impl AppRunbookRuntime {
    pub(super) fn new(state: Arc<ServerState>) -> Self {
        let (changes_tx, _) = tokio::sync::broadcast::channel(RUNBOOK_CHANGE_CHANNEL_CAPACITY);
        Self { state, changes_tx }
    }

    async fn read_runbook_markdown(
        &self,
        work_item_id: &str,
        source_kind: &str,
        description: &str,
    ) -> Result<String, Box<Status>> {
        if source_kind != "repo_doc" {
            return Ok(description.to_owned());
        }
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        let source = tokio::task::spawn_blocking(move || state.work_db.work_item_document_source(&id))
            .await
            .map_err(|error| Box::new(Status::internal(error.to_string())))?
            .map_err(|error| {
                tracing::error!(%error, work_item_id, "failed to resolve runbook document source");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
        match source {
            Some(WorkItemDocumentSource::Resolved {
                repo_remote_url,
                path,
                git_ref,
            }) => self
                .state
                .design_docs
                .read_markdown_doc_uncached(&repo_remote_url, &path, &git_ref)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, work_item_id, %path, "failed to read runbook document");
                    Box::new(Status::failed_precondition(format!(
                        "Could not read runbook document `{path}`: {error}"
                    )))
                }),
            Some(WorkItemDocumentSource::Broken { reason }) => {
                tracing::warn!(work_item_id, %reason, "runbook document link is broken");
                Err(Box::new(Status::failed_precondition(
                    "This runbook has a document link, but no repository is set to read it from.",
                )))
            }
            None => Err(Box::new(Status::not_found(format!(
                "runbook document source missing for {work_item_id}"
            )))),
        }
    }
}

#[async_trait::async_trait]
impl RunbookRuntime for AppRunbookRuntime {
    async fn load_runbook_snapshot(&self, work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>> {
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        let (run, task) = tokio::task::spawn_blocking(move || {
            let run = state.work_db.get_runbook(&id).map_err(|error| {
                tracing::error!(%error, work_item_id = %id, "failed to load runbook run");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
            let Some(run) = run else {
                return Err(Box::new(Status::not_found(format!("no runbook for work item {id}"))));
            };
            let item = state.work_db.get_work_item(&id).map_err(|error| {
                tracing::error!(%error, work_item_id = %id, "failed to load runbook task");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
            let task = match item {
                boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
                _ => return Err(Box::new(Status::not_found(format!("work item {id} is not a task")))),
            };
            Ok((run, task))
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))??;

        let markdown = self
            .read_runbook_markdown(work_item_id, &run.source_kind, &task.description)
            .await?;
        let can_complete = task
            .navigator
            .as_deref()
            .and_then(|nav| nav.root.as_ref())
            .and_then(|root| root.runbook.as_ref())
            .is_some_and(|proj| proj.can_complete);
        let snapshot = build_runbook_snapshot_from_markdown(&run, &markdown, &task.name, can_complete)?;
        Ok(RunbookSnapshotState { snapshot })
    }

    async fn run_check(
        &self,
        _caller: RunbookCaller,
        _request: ClientRunCheckRequest,
    ) -> Result<ClientRunCheckResponse, Box<Status>> {
        Err(Box::new(Status::failed_precondition(
            "runbook check runner is not configured yet",
        )))
    }

    async fn record_local_signing_check(
        &self,
        _caller: RunbookCaller,
        _work_item_id: &str,
        _step_id: &str,
        _facts: LocalSigningFacts,
    ) -> Result<ClientRecordLocalSigningCheckResponse, Box<Status>> {
        Err(Box::new(Status::failed_precondition(
            "runbook check runner is not configured yet",
        )))
    }

    async fn mark_unverifiable_step_done(
        &self,
        _caller: RunbookCaller,
        request: ClientMarkUnverifiableStepDoneRequest,
    ) -> Result<ClientMarkUnverifiableStepDoneResponse, Box<Status>> {
        let state = self.state.clone();
        let changes_tx = self.changes_tx.clone();
        tokio::task::spawn_blocking(move || {
            let run = state
                .work_db
                .get_runbook(&request.work_item_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %request.work_item_id, "failed to load runbook");
                    Box::new(Status::internal("runbook storage is unavailable"))
                })?
                .ok_or_else(|| {
                    Box::new(Status::not_found(format!(
                        "no runbook for work item {}",
                        request.work_item_id
                    )))
                })?;
            state
                .work_db
                .mark_unverifiable_step_done(&run.id, &request.step_id, request.done)
                .map_err(|error| Box::new(Status::failed_precondition(error.to_string())))?;
            let updated = state
                .work_db
                .get_runbook(&request.work_item_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %request.work_item_id, "failed to reload runbook");
                    Box::new(Status::internal("runbook storage is unavailable"))
                })?
                .ok_or_else(|| Box::new(Status::internal("runbook vanished after update")))?;
            let step_state = updated
                .steps
                .iter()
                .find(|s| s.step_id == request.step_id)
                .map(|s| proto_step_state(s.state))
                .ok_or_else(|| Box::new(Status::not_found(format!("unknown step {}", request.step_id))))?;
            let _ = changes_tx.send(RunbookChange {
                work_item_id: request.work_item_id,
            });
            Ok(ClientMarkUnverifiableStepDoneResponse {
                run_id: updated.id,
                step_id: request.step_id,
                state: step_state as i32,
            })
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))?
    }

    fn subscribe_runbook_changes(&self) -> tokio::sync::broadcast::Receiver<RunbookChange> {
        self.changes_tx.subscribe()
    }
}
