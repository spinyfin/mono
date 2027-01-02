//! Thin `RunbookRuntime` adapter backed by `WorkDb`, `design_docs`, and `CheckRunner`.

use super::*;
use boss_client_grpc::{
    ClientMarkUnverifiableStepDoneRequest, ClientMarkUnverifiableStepDoneResponse,
    ClientRecordLocalSigningCheckResponse, ClientRunCheckRequest, ClientRunCheckResponse, ClientRunCheckStepResult,
    ClientRunbookCheckReason, ClientRunbookStepState, RunbookCaller, RunbookChange, RunbookRuntime,
    RunbookSnapshotState, Status, build_runbook_snapshot_from_markdown, proto_step_state,
};
use boss_engine_storage_values::runbook::{LocalSigningFacts, RunbookRun};
use boss_event_bus::{Event, EventKind, TopicFilter};
use boss_runbook_checks::poller::ActiveBuildPoller;
use boss_runbook_checks::{CheckRunner, CheckRunnerConfig, CheckTriggerReason, RunCheckRequest as CheckRunRequest};
use boss_runbook_format::Runbook as ParsedRunbook;

const RUNBOOK_CHANGE_CHANNEL_CAPACITY: usize = 256;

struct PreparedRunbook {
    run: RunbookRun,
    markdown: String,
    definition: ParsedRunbook,
    task_title: String,
    can_complete: bool,
}

#[derive(Clone)]
pub(super) struct AppRunbookRuntime {
    state: Arc<ServerState>,
    changes_tx: tokio::sync::broadcast::Sender<RunbookChange>,
    check_runner: Arc<CheckRunner>,
}

impl AppRunbookRuntime {
    pub(super) fn new(state: Arc<ServerState>) -> Self {
        let (changes_tx, _) = tokio::sync::broadcast::channel(RUNBOOK_CHANGE_CHANNEL_CAPACITY);
        let check_runner = Arc::new(CheckRunner::new(
            (*state.work_db).clone(),
            CheckRunnerConfig::default(),
            None,
            None,
            ActiveBuildPoller::default(),
        ));
        let bus = state.work_db.event_bus().clone();
        let tx = changes_tx.clone();
        boss_task_scope::spawn(async move {
            let mut sub = bus.subscribe(TopicFilter::kind(EventKind::WorkItemChanged));
            while let Some(event) = sub.recv().await {
                if let Event::WorkItemChanged { task_id, .. } = event {
                    let _ = tx.send(RunbookChange { work_item_id: task_id });
                }
            }
        });
        Self {
            state,
            changes_tx,
            check_runner,
        }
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

    async fn load_task(&self, work_item_id: &str) -> Result<boss_protocol::Task, Box<Status>> {
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let item = state.work_db.get_work_item(&id).map_err(|error| {
                tracing::error!(%error, work_item_id = %id, "failed to load runbook task");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
            match item {
                boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => Ok(task),
                _ => Err(Box::new(Status::not_found(format!("work item {id} is not a task")))),
            }
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))?
    }

    async fn resolve_source(&self, task: &boss_protocol::Task) -> Result<(String, Option<String>), Box<Status>> {
        let state = self.state.clone();
        let id = task.id.clone();
        let source = tokio::task::spawn_blocking(move || state.work_db.work_item_document_source(&id))
            .await
            .map_err(|error| Box::new(Status::internal(error.to_string())))?
            .map_err(|error| {
                tracing::error!(%error, work_item_id = %task.id, "failed to resolve runbook document source");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
        match source {
            Some(WorkItemDocumentSource::Resolved { path, .. }) => {
                let markdown = self
                    .read_runbook_markdown(&task.id, "repo_doc", &task.description)
                    .await?;
                Ok((markdown, Some(path)))
            }
            Some(WorkItemDocumentSource::Broken { .. }) => {
                let markdown = self
                    .read_runbook_markdown(&task.id, "repo_doc", &task.description)
                    .await?;
                Ok((markdown, None))
            }
            None => Ok((task.description.clone(), None)),
        }
    }

    async fn prepare_runbook(&self, work_item_id: &str) -> Result<PreparedRunbook, Box<Status>> {
        let task = self.load_task(work_item_id).await?;
        let (markdown, source_path) = self.resolve_source(&task).await?;
        let definition = boss_runbook_format::parse(&markdown).map_err(|diagnostics| {
            tracing::warn!(work_item_id, ?diagnostics, "failed to parse runbook definition");
            Box::new(Status::failed_precondition("runbook definition could not be parsed"))
        })?;
        if !definition.is_runbook {
            return Err(Box::new(Status::not_found(format!(
                "no runbook for work item {work_item_id}"
            ))));
        }
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        let markdown_for_db = markdown.clone();
        let (run, can_complete) = tokio::task::spawn_blocking(move || {
            state
                .work_db
                .reconcile_runbook(&id, &markdown_for_db, source_path.as_deref())
                .map_err(|error| {
                    tracing::warn!(%error, work_item_id = %id, "failed to reconcile runbook");
                    let message = error.to_string();
                    if message.contains("not found") {
                        Box::new(Status::not_found(message))
                    } else {
                        Box::new(Status::failed_precondition(message))
                    }
                })?;
            let run = state.work_db.get_runbook(&id).map_err(|error| {
                tracing::error!(%error, work_item_id = %id, "failed to load runbook run");
                Box::new(Status::internal("runbook storage is unavailable"))
            })?;
            let Some(run) = run else {
                return Err(Box::new(Status::not_found(format!("no runbook for work item {id}"))));
            };
            let can_complete = state
                .work_db
                .runbook_projection(&id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %id, "failed to load runbook projection");
                    Box::new(Status::internal("runbook storage is unavailable"))
                })?
                .is_some_and(|projection| projection.can_complete);
            Ok((run, can_complete))
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))??;
        Ok(PreparedRunbook {
            run,
            markdown,
            definition,
            task_title: task.name,
            can_complete,
        })
    }

    fn map_check_reason(reason: i32) -> Result<CheckTriggerReason, Box<Status>> {
        match ClientRunbookCheckReason::try_from(reason) {
            Ok(ClientRunbookCheckReason::Explicit) => Ok(CheckTriggerReason::Explicit),
            Ok(ClientRunbookCheckReason::Refocus) => Ok(CheckTriggerReason::Refocus),
            Ok(ClientRunbookCheckReason::TerminalCommandFinished) => Ok(CheckTriggerReason::TerminalCommandFinished),
            _ => Err(Box::new(Status::invalid_argument("invalid runbook check reason"))),
        }
    }

    fn map_runner_error(error: anyhow::Error) -> Box<Status> {
        let message = error.to_string();
        if message.contains("unknown runbook step") {
            Box::new(Status::not_found(message))
        } else {
            Box::new(Status::failed_precondition(message))
        }
    }

    fn map_check_results(
        run: &RunbookRun,
        responses: Vec<boss_runbook_checks::RunCheckResponse>,
    ) -> Result<ClientRunCheckResponse, Box<Status>> {
        if responses.iter().any(|response| response.skipped_disabled) {
            return Err(Box::new(Status::failed_precondition("runbook surface is disabled")));
        }
        let results = responses
            .into_iter()
            .map(|response| {
                let state = run
                    .steps
                    .iter()
                    .find(|step| step.step_id == response.step_id)
                    .map(|step| proto_step_state(step.state) as i32)
                    .unwrap_or(ClientRunbookStepState::Unspecified as i32);
                ClientRunCheckStepResult {
                    step_id: response.step_id,
                    skipped_fresh: response.skipped_fresh,
                    skipped_uncheckable: response.skipped_uncheckable,
                    unavailable: response.unavailable,
                    state,
                    summary: response.summary,
                }
            })
            .collect();
        Ok(ClientRunCheckResponse {
            run_id: run.id.clone(),
            results,
        })
    }
}

#[async_trait::async_trait]
impl RunbookRuntime for AppRunbookRuntime {
    async fn load_runbook_snapshot(&self, work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>> {
        let prepared = self.prepare_runbook(work_item_id).await?;
        let snapshot = build_runbook_snapshot_from_markdown(
            &prepared.run,
            &prepared.markdown,
            &prepared.task_title,
            prepared.can_complete,
        )?;
        Ok(RunbookSnapshotState { snapshot })
    }

    async fn run_check(
        &self,
        _caller: RunbookCaller,
        request: ClientRunCheckRequest,
    ) -> Result<ClientRunCheckResponse, Box<Status>> {
        let prepared = self.prepare_runbook(&request.work_item_id).await?;
        let reason = Self::map_check_reason(request.reason)?;
        let responses = if request.step_id.is_empty() {
            self.check_runner
                .run_all(&prepared.definition, &request.work_item_id, reason)
                .await
                .map_err(Self::map_runner_error)?
        } else {
            vec![
                self.check_runner
                    .run_step(
                        &prepared.definition,
                        CheckRunRequest::builder()
                            .work_item_id(&request.work_item_id)
                            .step_id(&request.step_id)
                            .reason(reason)
                            .build(),
                    )
                    .await
                    .map_err(Self::map_runner_error)?,
            ]
        };
        let state = self.state.clone();
        let id = request.work_item_id.clone();
        let run = tokio::task::spawn_blocking(move || {
            state
                .work_db
                .get_runbook(&id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %id, "failed to reload runbook after check");
                    Box::new(Status::internal("runbook storage is unavailable"))
                })?
                .ok_or_else(|| Box::new(Status::not_found(format!("no runbook for work item {id}"))))
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))??;
        Self::map_check_results(&run, responses)
    }

    async fn record_local_signing_check(
        &self,
        _caller: RunbookCaller,
        work_item_id: &str,
        step_id: &str,
        facts: LocalSigningFacts,
    ) -> Result<ClientRecordLocalSigningCheckResponse, Box<Status>> {
        let prepared = self.prepare_runbook(work_item_id).await?;
        let now_ms = i64::try_from(boss_engine_utils::epoch_time::now_epoch_ms()).unwrap_or(i64::MAX);
        let response = self
            .check_runner
            .record_local_signing_check(&prepared.definition, work_item_id, step_id, facts, now_ms)
            .await
            .map_err(Self::map_runner_error)?;
        if response.skipped_disabled {
            return Err(Box::new(Status::failed_precondition("runbook surface is disabled")));
        }
        let state = self.state.clone();
        let id = work_item_id.to_owned();
        let step = step_id.to_owned();
        let run = tokio::task::spawn_blocking(move || {
            state
                .work_db
                .get_runbook(&id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id = %id, "failed to reload runbook after signing check");
                    Box::new(Status::internal("runbook storage is unavailable"))
                })?
                .ok_or_else(|| Box::new(Status::not_found(format!("no runbook for work item {id}"))))
        })
        .await
        .map_err(|error| Box::new(Status::internal(error.to_string())))??;
        let step_state = run
            .steps
            .iter()
            .find(|s| s.step_id == step)
            .map(|s| proto_step_state(s.state))
            .ok_or_else(|| Box::new(Status::not_found(format!("unknown step {step}"))))?;
        Ok(ClientRecordLocalSigningCheckResponse {
            run_id: run.id,
            step_id: step,
            state: step_state as i32,
            summary: response.summary,
        })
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
