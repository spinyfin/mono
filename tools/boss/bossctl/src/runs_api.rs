//! Typed worker- and run-inspection client over `boss.client.v1.RunsService`.
//!
//! Each operation calls the engine's client API first and falls back to the
//! older frontend socket **only** when the engine reports
//! `client_operator_api` disabled. Missing API sockets, `UNIMPLEMENTED`,
//! unreachable engines, permission denials, and other disabled flags always
//! surface as errors.

use anyhow::{Context, Result, bail};
use boss_client::{BossClient, RpcCallError};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{
    FrontendEvent, HostedPaneStatus, LiveStatusDebugReport, LiveWorkerState, TaskRuntime, TmuxWorkerStatus,
    WorkExecution, WorkRun, WorkerPoolEntry, WorkspacePoolEntry, rpc,
};
use boss_protocol_client_convert::{
    hosted_pane_status_from_proto, launch_prompt_state_from_proto, launch_prompt_summary_from_proto,
    live_status_debug_report_from_proto, live_worker_state_from_proto, probe_delivery_state_from_proto,
    probe_resume_evidence_from_proto, task_runtime_from_proto, tmux_worker_status_from_proto,
    work_execution_from_proto, work_run_from_proto, worker_pool_entry_from_proto, workspace_pool_entry_from_proto,
};
use boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient;
use boss_protocol_client_operator::v1::{
    GetExecutionRequest, GetLaunchPromptRequest, GetLiveStatusDiagnosticsRequest, GetPoolSummariesRequest,
    GetProbeStatusRequest, GetRunRequest, GetTaskRuntimeRequest, ListLiveWorkersRequest, ListRunsRequest,
    ListWorkerPanesRequest,
};
use tonic::transport::Channel;
use tonic::{Code, Status};

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, disabled_by_flag_error, request};
use crate::{connect, typed_rpc_reply};

const LIST_LIVE_WORKERS_PATH: &str = "/boss.client.v1.RunsService/ListLiveWorkers";
const LIST_WORKER_PANES_PATH: &str = "/boss.client.v1.RunsService/ListWorkerPanes";
const GET_EXECUTION_PATH: &str = "/boss.client.v1.RunsService/GetExecution";
const GET_RUN_PATH: &str = "/boss.client.v1.RunsService/GetRun";
const LIST_RUNS_PATH: &str = "/boss.client.v1.RunsService/ListRuns";
const GET_TASK_RUNTIME_PATH: &str = "/boss.client.v1.RunsService/GetTaskRuntime";
const GET_POOL_SUMMARIES_PATH: &str = "/boss.client.v1.RunsService/GetPoolSummaries";
const GET_LAUNCH_PROMPT_PATH: &str = "/boss.client.v1.RunsService/GetLaunchPrompt";
const GET_PROBE_STATUS_PATH: &str = "/boss.client.v1.RunsService/GetProbeStatus";
const GET_LIVE_STATUS_DIAGNOSTICS_PATH: &str = "/boss.client.v1.RunsService/GetLiveStatusDiagnostics";

/// Distinguishes engine reply refusals from transport/auth/API failures so
/// best-effort status enrichments keep their existing behavior.
pub(crate) enum InspectionError {
    Reply(String),
    Transport(anyhow::Error),
}

impl InspectionError {
    pub(crate) fn into_anyhow(self, sending: &str, rejected: &str) -> anyhow::Error {
        match self {
            Self::Reply(message) => anyhow::anyhow!("engine rejected {rejected}: {message}"),
            Self::Transport(error) => error.context(sending.to_owned()),
        }
    }
}

fn from_rpc_error(error: RpcCallError) -> InspectionError {
    match error {
        RpcCallError::Transport(err) => InspectionError::Transport(err),
        RpcCallError::Reply(event) => match *event {
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                InspectionError::Reply(message)
            }
            FrontendEvent::WorkerTierDenied { denial } => {
                InspectionError::Transport(anyhow::anyhow!("{}", denial.message))
            }
            other => InspectionError::Transport(anyhow::anyhow!("engine returned unexpected response: {other:?}")),
        },
    }
}

fn from_status(api: &ApiClient, path: &str, status: Status) -> InspectionError {
    if matches!(
        status.code(),
        Code::FailedPrecondition | Code::NotFound | Code::InvalidArgument
    ) {
        InspectionError::Reply(status.message().to_owned())
    } else {
        InspectionError::Transport(api.explain_call_status(path, status))
    }
}

enum CallDecision<T> {
    Ready(T),
    FallbackLegacy,
}

pub(crate) struct InspectionApi {
    socket_path: Option<String>,
    api: ApiClient,
    client: RunsServiceClient<Channel>,
    legacy: Option<BossClient>,
}

/// Client handle for worker- and run-inspection commands.
///
/// Opens the gRPC API connection up front; the older frontend socket is opened
/// lazily only when the engine reports `client_operator_api` off (or when a
/// command resolves a work-item selector via a still-legacy lookup).
pub(crate) enum InspectionClient {
    Api(Box<InspectionApi>),
    #[cfg(test)]
    LegacyOnly(Box<BossClient>),
}

impl InspectionClient {
    pub(crate) fn operator_api(&self) -> Option<&ApiClient> {
        match self {
            Self::Api(state) => Some(&state.api),
            #[cfg(test)]
            Self::LegacyOnly(_) => None,
        }
    }

    pub(crate) async fn connect(socket_path: &Option<String>) -> Result<Self> {
        let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
        let client = api.runs_client();
        Ok(Self::Api(Box::new(InspectionApi {
            socket_path: socket_path.clone(),
            api,
            client,
            legacy: None,
        })))
    }

    #[cfg(test)]
    pub(crate) fn legacy_only(client: BossClient) -> Self {
        Self::LegacyOnly(Box::new(client))
    }

    pub(crate) async fn legacy_client(&mut self) -> Result<&mut BossClient> {
        match self {
            Self::Api(state) => {
                if state.legacy.is_none() {
                    state.legacy = Some(connect(&state.socket_path).await?);
                }
                Ok(state.legacy.as_mut().expect("legacy client just connected"))
            }
            #[cfg(test)]
            Self::LegacyOnly(client) => Ok(client),
        }
    }

    async fn call_api<T, F, Fut>(&self, path: &str, call: F) -> Result<CallDecision<T>, InspectionError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, Status>>,
    {
        match self {
            Self::Api(state) => match state.api.call_outcome_with_status(path, call).await {
                Ok(ApiCallOutcome::Ok(value)) => Ok(CallDecision::Ready(value)),
                Ok(ApiCallOutcome::DisabledByFlag { flag, .. }) if flag == CLIENT_OPERATOR_API_FLAG => {
                    Ok(CallDecision::FallbackLegacy)
                }
                Ok(ApiCallOutcome::DisabledByFlag { flag, message }) => Err(InspectionError::Transport(
                    disabled_by_flag_error(path, &flag, &message),
                )),
                Err(status) => Err(from_status(&state.api, path, *status)),
            },
            #[cfg(test)]
            Self::LegacyOnly(_) => Ok(CallDecision::FallbackLegacy),
        }
    }

    fn runs_stub(&self) -> Option<RunsServiceClient<Channel>> {
        match self {
            Self::Api(state) => Some(state.client.clone()),
            #[cfg(test)]
            Self::LegacyOnly(_) => None,
        }
    }

    pub(crate) async fn list_live_workers(&mut self) -> Result<Vec<LiveWorkerState>> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(LIST_LIVE_WORKERS_PATH, || {
                let mut client = client.clone();
                async move { client.list_live_workers(request(ListLiveWorkersRequest {})).await }
            })
            .await
            .map_err(|err| err.into_anyhow("sending ListWorkerLiveStates", "list"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => response
                .into_inner()
                .states
                .into_iter()
                .map(live_worker_state_from_proto)
                .collect::<Result<_, _>>()
                .context("decoding ListLiveWorkers response"),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                let reply = typed_rpc_reply(
                    legacy.call(rpc::ListWorkerLiveStates).await,
                    "sending ListWorkerLiveStates",
                    "list",
                )?;
                Ok(reply.states)
            }
        }
    }

    pub(crate) async fn list_hosted_panes(&mut self) -> Result<Vec<HostedPaneStatus>> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(LIST_WORKER_PANES_PATH, || {
                let mut client = client.clone();
                let body = ListWorkerPanesRequest {
                    include_hosted: true,
                    include_tmux: false,
                };
                async move { client.list_worker_panes(request(body)).await }
            })
            .await
            .map_err(|err| err.into_anyhow("sending ListHostedPaneStatuses", "list"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => response
                .into_inner()
                .hosted_panes
                .into_iter()
                .map(hosted_pane_status_from_proto)
                .collect::<Result<_, _>>()
                .context("decoding ListWorkerPanes hosted response"),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                let reply = typed_rpc_reply(
                    legacy.call(rpc::ListHostedPaneStatuses).await,
                    "sending ListHostedPaneStatuses",
                    "list",
                )?;
                Ok(reply.panes)
            }
        }
    }

    pub(crate) async fn list_tmux_statuses(&mut self) -> Result<Vec<TmuxWorkerStatus>> {
        let decision = if let Some(client) = self.runs_stub() {
            match self
                .call_api(LIST_WORKER_PANES_PATH, || {
                    let mut client = client.clone();
                    let body = ListWorkerPanesRequest {
                        include_hosted: false,
                        include_tmux: true,
                    };
                    async move { client.list_worker_panes(request(body)).await }
                })
                .await
            {
                Ok(decision) => decision,
                Err(InspectionError::Reply(message)) => bail!("engine rejected tmux status list: {message}"),
                Err(InspectionError::Transport(error)) => {
                    return Err(error).context("sending ListTmuxWorkerStatuses");
                }
            }
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => response
                .into_inner()
                .tmux_statuses
                .into_iter()
                .map(tmux_worker_status_from_proto)
                .collect::<Result<_, _>>()
                .context("decoding ListWorkerPanes tmux response"),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                match legacy.call(rpc::ListTmuxWorkerStatuses).await {
                    Ok(reply) => Ok(reply.statuses),
                    Err(RpcCallError::Transport(error)) => Err(error).context("sending ListTmuxWorkerStatuses"),
                    Err(RpcCallError::Reply(event)) => match *event {
                        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                            bail!("engine rejected tmux status list: {message}")
                        }
                        other => bail!("engine returned unexpected tmux status response: {other:?}"),
                    },
                }
            }
        }
    }

    pub(crate) async fn get_execution(&mut self, id: &str) -> Result<WorkExecution, InspectionError> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_EXECUTION_PATH, || {
                let mut client = client.clone();
                let body = GetExecutionRequest { id: id.to_owned() };
                async move { client.get_execution(request(body)).await }
            })
            .await?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let proto = response.into_inner().execution.ok_or_else(|| {
                    InspectionError::Transport(anyhow::anyhow!("missing execution in GetExecution response"))
                })?;
                work_execution_from_proto(proto)
                    .context("decoding GetExecution response")
                    .map_err(InspectionError::Transport)
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await.map_err(InspectionError::Transport)?;
                legacy
                    .call(rpc::GetExecution { id: id.to_owned() })
                    .await
                    .map(|reply| reply.execution)
                    .map_err(from_rpc_error)
            }
        }
    }

    pub(crate) async fn get_run(&mut self, id: &str) -> Result<WorkRun, InspectionError> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_RUN_PATH, || {
                let mut client = client.clone();
                let body = GetRunRequest { id: id.to_owned() };
                async move { client.get_run(request(body)).await }
            })
            .await?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let proto = response
                    .into_inner()
                    .run
                    .ok_or_else(|| InspectionError::Transport(anyhow::anyhow!("missing run in GetRun response")))?;
                Ok(work_run_from_proto(proto))
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await.map_err(InspectionError::Transport)?;
                legacy
                    .call(rpc::GetRun { id: id.to_owned() })
                    .await
                    .map(|reply| reply.run)
                    .map_err(from_rpc_error)
            }
        }
    }

    pub(crate) async fn list_runs(&mut self, execution_id: &str) -> Result<Vec<WorkRun>, InspectionError> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(LIST_RUNS_PATH, || {
                let mut client = client.clone();
                let body = ListRunsRequest {
                    execution_id: execution_id.to_owned(),
                };
                async move { client.list_runs(request(body)).await }
            })
            .await?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => Ok(response
                .into_inner()
                .runs
                .into_iter()
                .map(work_run_from_proto)
                .collect()),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await.map_err(InspectionError::Transport)?;
                legacy
                    .call(rpc::ListRuns {
                        execution_id: execution_id.to_owned(),
                    })
                    .await
                    .map(|reply| reply.runs)
                    .map_err(from_rpc_error)
            }
        }
    }

    pub(crate) async fn get_task_runtime(&mut self, work_item_id: &str) -> Result<TaskRuntime, InspectionError> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_TASK_RUNTIME_PATH, || {
                let mut client = client.clone();
                let body = GetTaskRuntimeRequest {
                    work_item_id: work_item_id.to_owned(),
                };
                async move { client.get_task_runtime(request(body)).await }
            })
            .await?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let proto = response.into_inner().runtime.ok_or_else(|| {
                    InspectionError::Transport(anyhow::anyhow!("missing runtime in GetTaskRuntime response"))
                })?;
                task_runtime_from_proto(proto)
                    .context("decoding GetTaskRuntime response")
                    .map_err(InspectionError::Transport)
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await.map_err(InspectionError::Transport)?;
                legacy
                    .call(rpc::GetTaskRuntime {
                        work_item_id: work_item_id.to_owned(),
                    })
                    .await
                    .map(|reply| reply.runtime)
                    .map_err(from_rpc_error)
            }
        }
    }

    pub(crate) async fn worker_pool_summary(&mut self) -> Result<Vec<WorkerPoolEntry>> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_POOL_SUMMARIES_PATH, || {
                let mut client = client.clone();
                let body = GetPoolSummariesRequest {
                    include_workers: true,
                    include_workspaces: false,
                };
                async move { client.get_pool_summaries(request(body)).await }
            })
            .await
            .map_err(|err| err.into_anyhow("sending WorkerPoolSummary", "pool summary"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => response
                .into_inner()
                .worker_pools
                .into_iter()
                .map(worker_pool_entry_from_proto)
                .collect::<Result<_, _>>()
                .context("decoding GetPoolSummaries worker response"),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                Ok(typed_rpc_reply(
                    legacy.call(rpc::WorkerPoolSummary).await,
                    "sending WorkerPoolSummary",
                    "pool summary",
                )?
                .pools)
            }
        }
    }

    pub(crate) async fn workspace_pool_summary(&mut self) -> Result<Vec<WorkspacePoolEntry>> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_POOL_SUMMARIES_PATH, || {
                let mut client = client.clone();
                let body = GetPoolSummariesRequest {
                    include_workers: false,
                    include_workspaces: true,
                };
                async move { client.get_pool_summaries(request(body)).await }
            })
            .await
            .map_err(|err| err.into_anyhow("sending WorkspacePoolSummary", "workspace summary"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => Ok(response
                .into_inner()
                .workspaces
                .into_iter()
                .map(workspace_pool_entry_from_proto)
                .collect()),
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                Ok(typed_rpc_reply(
                    legacy.call(rpc::WorkspacePoolSummary).await,
                    "sending WorkspacePoolSummary",
                    "workspace summary",
                )?
                .workspaces)
            }
        }
    }

    pub(crate) async fn get_launch_prompt(
        &mut self,
        execution_id: &str,
        launch_id: Option<i64>,
    ) -> Result<rpc::replies::ExecutionLaunchPrompt> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_LAUNCH_PROMPT_PATH, || {
                let mut client = client.clone();
                let body = GetLaunchPromptRequest {
                    execution_id: execution_id.to_owned(),
                    launch_id,
                };
                async move { client.get_launch_prompt(request(body)).await }
            })
            .await
            .map_err(|err| err.into_anyhow("sending GetExecutionLaunchPrompt", "prompt read"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let body = response.into_inner();
                Ok(rpc::replies::ExecutionLaunchPrompt {
                    execution_id: body.execution_id,
                    state: launch_prompt_state_from_proto(body.state).context("decoding launch prompt state")?,
                    launch: body.launch.map(launch_prompt_summary_from_proto),
                    prompt: body.prompt,
                })
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                typed_rpc_reply(
                    legacy
                        .call(rpc::GetExecutionLaunchPrompt {
                            execution_id: execution_id.to_owned(),
                            launch_id,
                        })
                        .await,
                    "sending GetExecutionLaunchPrompt",
                    "prompt read",
                )
            }
        }
    }

    pub(crate) async fn get_probe_status(&mut self, probe_id: &str) -> Result<rpc::replies::ProbeStatusResult> {
        let decision = if let Some(client) = self.runs_stub() {
            match self
                .call_api(GET_PROBE_STATUS_PATH, || {
                    let mut client = client.clone();
                    let body = GetProbeStatusRequest {
                        probe_id: probe_id.to_owned(),
                    };
                    async move { client.get_probe_status(request(body)).await }
                })
                .await
            {
                Ok(decision) => decision,
                Err(InspectionError::Reply(message)) => bail!("engine could not report probe status: {message}"),
                Err(InspectionError::Transport(error)) => return Err(error).context("sending ProbeStatus"),
            }
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let body = response.into_inner();
                Ok(rpc::replies::ProbeStatusResult {
                    run_id: body.run_id,
                    probe_id: body.probe_id,
                    state: probe_delivery_state_from_proto(body.state).context("decoding probe delivery state")?,
                    urgent: body.urgent,
                    detail: body.detail,
                    submitted: body.submitted,
                    resumed: body
                        .resumed
                        .map(probe_resume_evidence_from_proto)
                        .transpose()
                        .context("decoding probe resume evidence")?,
                })
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                match legacy
                    .call(rpc::ProbeStatus {
                        probe_id: probe_id.to_owned(),
                    })
                    .await
                {
                    Ok(reply) => Ok(reply),
                    Err(RpcCallError::Transport(error)) => Err(error).context("sending ProbeStatus"),
                    Err(RpcCallError::Reply(event)) => match *event {
                        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                            bail!("engine could not report probe status: {message}")
                        }
                        other => bail!("engine returned unexpected response: {other:?}"),
                    },
                }
            }
        }
    }

    pub(crate) async fn live_status_debug(&mut self) -> Result<LiveStatusDebugReport> {
        let decision = if let Some(client) = self.runs_stub() {
            self.call_api(GET_LIVE_STATUS_DIAGNOSTICS_PATH, || {
                let mut client = client.clone();
                async move {
                    client
                        .get_live_status_diagnostics(request(GetLiveStatusDiagnosticsRequest {}))
                        .await
                }
            })
            .await
            .map_err(|err| err.into_anyhow("sending DebugLiveStatusPipeline", "live-status debug"))?
        } else {
            CallDecision::FallbackLegacy
        };
        match decision {
            CallDecision::Ready(response) => {
                let proto = response
                    .into_inner()
                    .report
                    .ok_or_else(|| anyhow::anyhow!("missing report in GetLiveStatusDiagnostics response"))?;
                live_status_debug_report_from_proto(proto).context("decoding GetLiveStatusDiagnostics response")
            }
            CallDecision::FallbackLegacy => {
                let legacy = self.legacy_client().await?;
                Ok(typed_rpc_reply(
                    legacy.call(rpc::DebugLiveStatusPipeline).await,
                    "sending DebugLiveStatusPipeline",
                    "live-status debug",
                )?
                .report)
            }
        }
    }
}
