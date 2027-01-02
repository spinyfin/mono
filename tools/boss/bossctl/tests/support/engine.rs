//! The real operator services and feature-flag store behind a real
//! `ClientServer`, and a runner for the `bossctl` binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{
    BoardChange, BoardRuntime, ClientServer, ClientServerStart, EngineHealth, EngineStatus, LocalOperationAdmission,
    NavigatorProductSnapshot, RunningServer, board_service,
};
use boss_client_operator::{OperatorServices, RetentionPassPolicy, RetentionPassReport, RetentionPassTarget};
use boss_client_operator_test_support::{RuntimeExtension, TestRuntime};
use boss_feature_flags::{FeatureFlagsStore, experiment_list_entry};
use boss_protocol::{
    BedrockBudgetState, BedrockMaxWorkersSetting, BedrockMonthlyBudgetStatus, BranchNaming, CiJobFailureClassification,
    CiJobLogExcerpt, CiJobRetryReceipt, CoordinatorAccess, CoordinatorConfigStatus, CoordinatorsConfigSnapshot,
    DispatchFocusAction, DispatchFocusState, DispatchFocusTarget, DispatchFocusTargetKind, DispatchPauseScope,
    DispatcherStatsReport, DriverEffectiveRouting, DriverTrafficLevelsStatus, DriverTrafficSplit, EngineHealthReport,
    ExecutionExperiments, ExecutionKind, ExecutionStatus, ExperimentApplication, FeatureFlagSnapshot, FrontendEvent,
    FrontendRequest, FrontendRequestEnvelope, HostedPaneState, HostedPaneStatus, LaunchExperimentDirective,
    LaunchInstructionPayload, LaunchOptionsSummary, LaunchPromptState, LaunchPromptSummary, LiveStatusDebugReport,
    LiveStatusSlotDebug, LiveWorkerState, MergeClickHistoryReport, MetricLiveEntry, OpenRouterBudgetState,
    OpenRouterMaxWorkersSetting, OpenRouterWeeklyBudgetStatus, ProbeDeliveryState, ProbeResumeEvidence, ReviewDrivers,
    SelectedProductState, StuckReport, Task, TaskKind, TaskRuntime, TaskStatus, TmuxAdoptionState, TmuxWorkerStatus,
    WorkExecution, WorkItem, WorkRun, WorkerActivity, WorkerPoolClaimEntry, WorkerPoolEntry, WorkspacePoolEntry,
};
use boss_protocol_client::v1::ListAttachmentsResponse;
use boss_work_db::{PRE_MERGE_BATCH_RESERVATION_UNITS, WorkDb};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, watch};
use tonic::Status;

/// A work item with no live worker, for the work-item form of `agents status`.
pub const PARKED_WORK_ITEM_ID: &str = "task_parity_parked";

/// Worker-inspection requests in arrival order, `Debug`-formatted.
type RequestLog = Arc<std::sync::Mutex<Vec<String>>>;

type RetentionCalls = Arc<std::sync::Mutex<Vec<(RetentionPassTarget, Option<RetentionPassPolicy>, bool)>>>;

pub const TRANSCRIPT_LINES: &[&str] = &[
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello from grok"}}}}"#,
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"echo hi"}}}}"#,
    r#"{"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","rawOutput":{"exit_code":0,"output":"hi"}}}}"#,
];

pub fn fixture_transcript_reply(run_id: String, lines: usize) -> FrontendEvent {
    let (all, driver) = match run_id.as_str() {
        "run_missing" => {
            return FrontendEvent::Error {
                message: "unknown run: run_missing".into(),
            };
        }
        "run_large_5mb" => {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{}"}}]}}}}"#,
                "a".repeat(5 * 1024 * 1024)
            );
            (vec![line], Some("claude".to_owned()))
        }
        "run_large_36mb" => {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{}"}}]}}}}"#,
                "b".repeat(9 * 1024 * 1024)
            );
            (vec![line; 4], Some("claude".to_owned()))
        }
        _ => (
            TRANSCRIPT_LINES.iter().map(|line| (*line).to_owned()).collect(),
            Some("grok".to_owned()),
        ),
    };
    let (tail, truncated) = if lines == 0 || lines >= all.len() {
        (all, false)
    } else {
        (all[all.len() - lines..].to_vec(), true)
    };
    FrontendEvent::RunTranscriptTail {
        run_id,
        transcript_path: "/tmp/parity-transcript.jsonl".to_owned(),
        lines: tail,
        truncated,
        driver,
    }
}

pub fn fixture_inspection_reply(request: &FrontendRequest) -> Option<FrontendEvent> {
    let live_state = || {
        let mut state = LiveWorkerState::new_spawning(1, "exec_parity_1", "claude-opus-4-7", 4321, None);
        state.name = "Data".to_owned();
        state.activity = WorkerActivity::Working;
        state.execution_id = Some("exec_parity_1".to_owned());
        state.work_item_id = Some("task_parity_1".to_owned());
        state.work_item_name = Some("Parity task".to_owned());
        state.pool = Some("main".to_owned());
        state.kind = Some("task_implementation".to_owned());
        state.live_status = Some("inspecting worker API".to_owned());
        state.live_status_at = Some("2027-01-01T00:00:00Z".to_owned());
        state.tmux_hosted = Some(true);
        state.experiments = ExecutionExperiments {
            arms: Some([("terse_worker_output".to_owned(), "treatment".to_owned())].into()),
            launch: None,
            family: None,
        };
        state
    };
    let sample_exec = |id: &str, last_error: Option<&str>| {
        WorkExecution::builder()
            .id(id.to_owned())
            .work_item_id("task_parity_1")
            .kind(ExecutionKind::TaskImplementation)
            .status(ExecutionStatus::Running)
            .repo_remote_url("git@github.com:spinyfin/mono.git")
            .created_at("1800000000")
            .maybe_last_error(last_error.map(str::to_owned))
            .build()
    };
    let sample_run = || {
        WorkRun::builder()
            .id("run_parity_1")
            .agent_id("worker-1")
            .execution_id("exec_parity_1")
            .created_at("1800000001")
            .status("failed")
            .error_text("pre-start parity error")
            .build()
    };
    let event = match request {
        FrontendRequest::ListWorkerLiveStates => FrontendEvent::WorkerLiveStatesList {
            sequence: 5,
            states: vec![live_state()],
            doing_sections: Default::default(),
            queued_dispatch: Default::default(),
        },
        FrontendRequest::ListHostedPaneStatuses => FrontendEvent::HostedPaneStatusList {
            panes: vec![
                HostedPaneStatus {
                    slot_id: 1,
                    run_id: "exec_parity_1".to_owned(),
                    crew_name: "Data".to_owned(),
                    summary: Some("inspecting worker API".to_owned()),
                    task_title: Some("Parity task".to_owned()),
                    state: HostedPaneState::Live,
                },
                HostedPaneStatus {
                    slot_id: 2,
                    run_id: "exec_husk".to_owned(),
                    crew_name: "Riker".to_owned(),
                    summary: None,
                    task_title: None,
                    state: HostedPaneState::Husk,
                },
            ],
        },
        FrontendRequest::ListTmuxWorkerStatuses => FrontendEvent::TmuxWorkerStatusesList {
            statuses: vec![TmuxWorkerStatus {
                execution_id: "exec_parity_1".to_owned(),
                session_name: Some("boss-exec_parity_1".to_owned()),
                adoption_state: TmuxAdoptionState::Adopted,
                pane_dead: Some(false),
                last_output_at: Some("2027-01-01T00:00:00Z".to_owned()),
                attach_command: Some("tmux -L boss attach -t boss-exec_parity_1".to_owned()),
            }],
        },
        FrontendRequest::GetExecution { id } if id == "exec_parity_1" => FrontendEvent::ExecutionResult {
            execution: sample_exec(id, None),
        },
        FrontendRequest::GetExecution { id } if id == "exec_husk" => FrontendEvent::ExecutionResult {
            execution: sample_exec(id, Some("pane dropped")),
        },
        FrontendRequest::GetExecution { id } => FrontendEvent::WorkError {
            message: format!("unknown execution: {id}"),
        },
        FrontendRequest::GetRun { id } if id == "run_parity_1" => FrontendEvent::RunResult { run: sample_run() },
        FrontendRequest::GetRun { id } => FrontendEvent::WorkError {
            message: format!("unknown run: {id}"),
        },
        FrontendRequest::ListRuns { execution_id } => FrontendEvent::RunsList {
            execution_id: execution_id.clone(),
            runs: if execution_id == "exec_parity_1" {
                vec![sample_run()]
            } else {
                Vec::new()
            },
        },
        FrontendRequest::GetTaskRuntime { work_item_id } => FrontendEvent::TaskRuntimeResult {
            runtime: TaskRuntime::builder()
                .work_item_id(work_item_id.clone())
                .execution_id("exec_parity_1")
                .current_run_id("run_parity_1")
                .execution_status(ExecutionStatus::Running)
                .build(),
        },
        FrontendRequest::GetWorkItem { id } if id == PARKED_WORK_ITEM_ID => FrontendEvent::WorkItemResult {
            item: WorkItem::Task(
                Task::builder()
                    .id(PARKED_WORK_ITEM_ID)
                    .product_id("prod_parity")
                    .kind(TaskKind::Task)
                    .name("Parked parity task")
                    .description("")
                    .status(TaskStatus::Todo)
                    .created_at("1800000000")
                    .updated_at("1800000000")
                    .build(),
            ),
        },
        FrontendRequest::ListAttentionItemsForWorkItem { work_item_id } => {
            FrontendEvent::AttentionItemsForWorkItemList {
                work_item_id: work_item_id.clone(),
                items: Vec::new(),
            }
        }
        FrontendRequest::WorkerPoolSummary => FrontendEvent::WorkerPoolSummaryResult {
            pools: vec![WorkerPoolEntry {
                name: "main".to_owned(),
                capacity: 16,
                idle: 15,
                claims: vec![WorkerPoolClaimEntry {
                    worker_id: "worker-1".to_owned(),
                    execution_id: "exec_parity_1".to_owned(),
                    execution_status: Some("running".to_owned()),
                    work_item_id: Some("task_parity_1".to_owned()),
                    live: true,
                    spilled_from_pool: None,
                }],
                effective_cap: Some(8),
            }],
        },
        FrontendRequest::WorkspacePoolSummary => FrontendEvent::WorkspacePoolSummaryResult {
            workspaces: vec![WorkspacePoolEntry {
                workspace_id: "mono-parity".to_owned(),
                workspace_path: "/tmp/mono-parity".to_owned(),
                state: "leased".to_owned(),
                lease_id: Some("lease_1".to_owned()),
                holder: Some("boss".to_owned()),
                task: Some("Parity task".to_owned()),
                leased_at_epoch_s: Some(1800000000),
                lease_expires_at_epoch_s: Some(1800003600),
                execution_id: Some("exec_parity_1".to_owned()),
            }],
        },
        FrontendRequest::GetExecutionLaunchPrompt {
            execution_id,
            launch_id,
        } => FrontendEvent::ExecutionLaunchPrompt {
            execution_id: execution_id.clone(),
            state: LaunchPromptState::Recorded,
            launch: Some(LaunchPromptSummary {
                launch_id: launch_id.unwrap_or(3),
                driver: "codex".to_owned(),
                model: "gpt-5".to_owned(),
                transport: "tui".to_owned(),
                created_at: "2027-01-01T00:00:00Z".to_owned(),
                prompt_bytes: 20,
                arms: Some([("terse_worker_output".to_owned(), "treatment".to_owned())].into()),
                applications: [(
                    "terse_worker_output".to_owned(),
                    ExperimentApplication {
                        applied: true,
                        reason: None,
                        channel: Some("instructions".to_owned()),
                    },
                )]
                .into(),
                instruction_payload: None,
                instruction_payloads: Some(vec![LaunchInstructionPayload {
                    channel: "developer_instructions".to_owned(),
                    payload: "Stay concise.".to_owned(),
                }]),
                experiment_directives: Some(vec![LaunchExperimentDirective {
                    experiment: "terse_worker_output".to_owned(),
                    version: Some("v1".to_owned()),
                    directive: "Be terse.".to_owned(),
                    channel: "developer_instructions".to_owned(),
                }]),
                launch_options: Some(LaunchOptionsSummary {
                    lean_environment: true,
                    codex_background_terminal_timeout_ms: Some(30_000),
                    skip_prepush_checkleft_gate: false,
                }),
            }),
            prompt: Some("Investigate parity.\n".to_owned()),
        },
        FrontendRequest::ProbeStatus { probe_id } if probe_id == "probe-1" => FrontendEvent::ProbeStatusResult {
            run_id: "exec_parity_1".to_owned(),
            probe_id: probe_id.clone(),
            state: ProbeDeliveryState::Consumed,
            urgent: true,
            detail: Some("submitted=true; resumed=confirmed".to_owned()),
            submitted: Some(true),
            resumed: Some(ProbeResumeEvidence::Confirmed),
        },
        FrontendRequest::ProbeStatus { probe_id } => FrontendEvent::WorkError {
            message: format!("unknown probe id: {probe_id}"),
        },
        FrontendRequest::DebugLiveStatusPipeline => FrontendEvent::LiveStatusDebugReportEvent {
            report: LiveStatusDebugReport {
                engine_version: "1.0.0-parity".to_owned(),
                engine_build_sha: "deadbeef".to_owned(),
                engine_build_dirty: false,
                engine_build_time: "2027-01-01T00:00:00Z".to_owned(),
                engine_binary_fingerprint: "cafebabe".to_owned(),
                engine_process_started_at: "2027-01-01T00:00:01Z".to_owned(),
                anthropic_api_key_present: true,
                tracked_slot_count: 1,
                disabled_slot_count: 0,
                review_guide_reenqueue: None,
                dispatcher_stats: DispatcherStatsReport {
                    hook_events_total: 4,
                    transcript_path_persist_updated: 1,
                    last_hook_run_id: Some("run_parity_1".to_owned()),
                    last_hook_kind: Some("stop".to_owned()),
                    last_hook_at: Some("2027-01-01T00:00:02Z".to_owned()),
                    ..DispatcherStatsReport::default()
                },
                slots: vec![LiveStatusSlotDebug {
                    slot_id: 1,
                    task_running: true,
                    disabled: false,
                    last_trigger_kind: Some("stop".to_owned()),
                    last_trigger_at: Some("2027-01-01T00:00:02Z".to_owned()),
                    last_real_trigger_kind: Some("stop".to_owned()),
                    last_real_trigger_at: Some("2027-01-01T00:00:02Z".to_owned()),
                    last_synthetic_trigger_at: None,
                    last_outcome_tag: Some("success".to_owned()),
                    last_outcome_detail: Some("inspecting worker API".to_owned()),
                    last_outcome_at: Some("2027-01-01T00:00:03Z".to_owned()),
                    last_success_at: Some("2027-01-01T00:00:03Z".to_owned()),
                    last_success_text: Some("inspecting worker API".to_owned()),
                    transcript_path: Some("/tmp/parity.jsonl".to_owned()),
                    last_redacted_bytes: Some(256),
                }],
            },
        },
        _ => return None,
    };
    Some(event)
}

struct TrafficFixture {
    split: DriverTrafficSplit,
    max_workers: u32,
    openrouter_max_workers: u32,
    openrouter_budget_usd: u32,
    bedrock_budget_usd: u32,
}

#[derive(Clone)]
struct OperatorFixture {
    flags: Arc<FeatureFlagsStore>,
    traffic: Arc<Mutex<TrafficFixture>>,
    review_drivers: Arc<Mutex<ReviewDrivers>>,
}

fn wire_flag(snap: boss_feature_flags::FeatureFlagSnapshot) -> FeatureFlagSnapshot {
    FeatureFlagSnapshot {
        name: snap.name,
        description: snap.description,
        category: snap.category,
        default_enabled: snap.default_enabled,
        enabled: snap.enabled,
        capability_present: snap.capability_present,
        overridden: snap.overridden,
        state_since_epoch_s: snap.state_since_epoch_s,
        state_since_exact: snap.state_since_exact,
    }
}

fn traffic_result(traffic: &TrafficFixture) -> FrontendEvent {
    FrontendEvent::DriverTrafficSplitResult {
        split: traffic.split,
        routing: DriverEffectiveRouting {
            bedrock_max_workers: Some(BedrockMaxWorkersSetting {
                max_workers: traffic.max_workers,
                upper_bound: 8,
                cap_enabled: true,
            }),
            openrouter_max_workers: Some(OpenRouterMaxWorkersSetting {
                max_workers: traffic.openrouter_max_workers,
                upper_bound: 8,
            }),
            openrouter_budget: Some(
                OpenRouterWeeklyBudgetStatus::builder()
                    .week_key("2026-W52")
                    .limit_usd(traffic.openrouter_budget_usd)
                    .state(OpenRouterBudgetState::Ok)
                    .held(false)
                    .resets_at_epoch_s(1_800_000_000)
                    .build(),
            ),
            bedrock_budget: Some(
                BedrockMonthlyBudgetStatus::builder()
                    .month_key("2026-12")
                    .limit_usd(traffic.bedrock_budget_usd)
                    .state(BedrockBudgetState::Ok)
                    .held(false)
                    .resets_at_epoch_s(1_800_000_000)
                    .build(),
            ),
            ..DriverEffectiveRouting::default()
        },
        levels: DriverTrafficLevelsStatus::default(),
    }
}

fn sample_review_execution() -> WorkExecution {
    WorkExecution::builder()
        .id("exec-one")
        .work_item_id("chore-example")
        .repo_remote_url("https://github.com/example/repo")
        .kind(ExecutionKind::PrReview)
        .status(ExecutionStatus::Ready)
        .created_at("1700000000")
        .branch_naming(BranchNaming::BossExecPrefix)
        .build()
}

fn handle_moved_request(
    fixture: &OperatorFixture,
    request: FrontendRequest,
) -> Result<FrontendEvent, Box<FrontendRequest>> {
    Ok(match request {
        FrontendRequest::ListFeatureFlags => FrontendEvent::FeatureFlagsList {
            flags: fixture.flags.snapshot_all(None).into_iter().map(wire_flag).collect(),
            experiments: fixture
                .flags
                .list_experiments()
                .into_iter()
                .map(experiment_list_entry)
                .collect(),
        },
        FrontendRequest::SetFeatureFlag { name, enabled, source } => {
            if source.as_deref() != Some("bossctl") {
                return Ok(FrontendEvent::WorkError {
                    message: format!("unexpected flag source {source:?}"),
                });
            }
            match fixture.flags.set(&name, enabled) {
                Ok(()) => FrontendEvent::FeatureFlagSet { name, enabled },
                Err(error) => FrontendEvent::WorkError {
                    message: error.to_string(),
                },
            }
        }
        FrontendRequest::UnsetFeatureFlag { name, source } => {
            if source.as_deref() != Some("bossctl") {
                return Ok(FrontendEvent::WorkError {
                    message: format!("unexpected flag source {source:?}"),
                });
            }
            match fixture.flags.unset(&name) {
                Ok(_) => FrontendEvent::FeatureFlagSet {
                    enabled: fixture.flags.is_enabled(&name),
                    name,
                },
                Err(error) => FrontendEvent::WorkError {
                    message: error.to_string(),
                },
            }
        }
        FrontendRequest::GetDriverTrafficSplit => traffic_result(&fixture.traffic.lock().unwrap()),
        FrontendRequest::SetDriverTrafficLevel { .. } => traffic_result(&fixture.traffic.lock().unwrap()),
        FrontendRequest::SetDriverTrafficSplit { split } => {
            fixture.traffic.lock().unwrap().split = split;
            traffic_result(&fixture.traffic.lock().unwrap())
        }
        FrontendRequest::SetDriverPacingOverride { .. } => traffic_result(&fixture.traffic.lock().unwrap()),
        FrontendRequest::SetBedrockMaxWorkers { max_workers } => {
            fixture.traffic.lock().unwrap().max_workers = max_workers;
            traffic_result(&fixture.traffic.lock().unwrap())
        }
        FrontendRequest::SetOpenRouterWeeklyBudget { limit_usd } => {
            fixture.traffic.lock().unwrap().openrouter_budget_usd = limit_usd;
            traffic_result(&fixture.traffic.lock().unwrap())
        }
        FrontendRequest::SetBedrockMonthlyBudget { limit_usd } => {
            fixture.traffic.lock().unwrap().bedrock_budget_usd = limit_usd;
            traffic_result(&fixture.traffic.lock().unwrap())
        }
        FrontendRequest::SetOpenRouterMaxWorkers { max_workers } => {
            fixture.traffic.lock().unwrap().openrouter_max_workers = max_workers;
            traffic_result(&fixture.traffic.lock().unwrap())
        }
        FrontendRequest::TriggerPrReview { pr_number, .. } => match pr_number {
            1 => FrontendEvent::WorkError {
                message: format!(
                    "cannot start review batch: review-pool reservation capacity exhausted \
                     (requires {PRE_MERGE_BATCH_RESERVATION_UNITS} units)"
                ),
            },
            42 => FrontendEvent::PrReviewTriggered {
                execution: sample_review_execution(),
                work_item_id: "chore-example".into(),
                pr_url: "https://github.com/example/repo/pull/42".into(),
                batch_id: Some("batch-example".into()),
                batch_generation: Some(2),
                batch_execution_ids: vec!["exec-one".into(), "exec-two".into(), "exec-three".into()],
                already_active: false,
            },
            43 => FrontendEvent::PrReviewTriggered {
                execution: sample_review_execution(),
                work_item_id: "chore-example".into(),
                pr_url: "https://github.com/example/repo/pull/43".into(),
                batch_id: Some("batch-example".into()),
                batch_generation: Some(2),
                batch_execution_ids: vec!["exec-one".into(), "exec-two".into(), "exec-three".into()],
                already_active: true,
            },
            _ => FrontendEvent::PrReviewTriggered {
                execution: sample_review_execution(),
                work_item_id: "chore-example".into(),
                pr_url: format!("https://github.com/example/repo/pull/{pr_number}"),
                batch_id: None,
                batch_generation: None,
                batch_execution_ids: Vec::new(),
                already_active: false,
            },
        },
        FrontendRequest::GetReviewDrivers => FrontendEvent::ReviewDriversResult {
            current: fixture.review_drivers.lock().unwrap().clone(),
            eligible: vec!["agy".into(), "claude".into(), "codex".into()],
        },
        FrontendRequest::SetReviewDrivers { drivers } => {
            *fixture.review_drivers.lock().unwrap() = drivers.clone();
            FrontendEvent::ReviewDriversResult {
                current: drivers,
                eligible: vec!["agy".into(), "claude".into(), "codex".into()],
            }
        }
        FrontendRequest::GetMergeClickHistory { filter } => FrontendEvent::MergeClickHistory {
            report: MergeClickHistoryReport {
                filter,
                ..MergeClickHistoryReport::default()
            },
        },
        other => return Err(Box::new(other)),
    })
}

/// The metrics, retention, and local-request operations behind the fixture's
/// typed API surface.
#[derive(bon::Builder)]
struct EngineOperations {
    api_inspection_log: RequestLog,
    reads: Arc<AtomicUsize>,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    retention_calls: RetentionCalls,
    operator: OperatorFixture,
}

fn reset_live_entries(entries: &mut [MetricLiveEntry], name: Option<&str>) -> (u64, u64) {
    let mut counters = 0;
    let mut gauges = 0;
    for entry in entries.iter_mut() {
        if name.is_some_and(|name| entry.name != name) {
            continue;
        }
        entry.value = 0;
        match entry.kind.as_str() {
            "counter" => counters += 1,
            _ => gauges += 1,
        }
    }
    (counters, gauges)
}

#[async_trait::async_trait]
impl RuntimeExtension for EngineOperations {
    fn live_metrics(&self) -> Vec<MetricLiveEntry> {
        self.live_metrics.lock().unwrap().clone()
    }

    fn reset_live_metrics(&self, name: Option<&str>) -> (u64, u64) {
        reset_live_entries(&mut self.live_metrics.lock().unwrap(), name)
    }

    async fn run_retention_pass(
        &self,
        target: RetentionPassTarget,
        policy: Option<RetentionPassPolicy>,
        dry_run: bool,
    ) -> Result<RetentionPassReport, Box<Status>> {
        self.retention_calls.lock().unwrap().push((target, policy, dry_run));
        // The engine's retention passes are covered in their own crates. This
        // fixture returns fixed counts so the bossctl test exercises the typed
        // API path and rendering without linking the engine runtime.
        let report = match target {
            RetentionPassTarget::Executions => RetentionPassReport {
                deleted: 2,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::Attachments => RetentionPassReport {
                scanned: 1,
                reclaimed_rows: 1,
                deleted_blobs: 1,
                reclaimed_bytes: 4,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::CodexHomes => RetentionPassReport {
                scanned: 1,
                deleted: 1,
                deleted_bytes: 7,
                ..RetentionPassReport::default()
            },
            RetentionPassTarget::GrokHomes | RetentionPassTarget::AgyHomes => RetentionPassReport::default(),
        };
        Ok(report)
    }

    async fn dispatch_local_request(
        &self,
        _peer_pid: Option<i32>,
        request: FrontendRequest,
    ) -> Result<FrontendEvent, Box<Status>> {
        if let Some(event) = fixture_inspection_reply(&request) {
            self.api_inspection_log.lock().unwrap().push(format!("{request:?}"));
            self.reads.fetch_add(1, Ordering::SeqCst);
            return Ok(event);
        }
        if let FrontendRequest::TailRunTranscript { run_id, lines } = &request {
            self.reads.fetch_add(1, Ordering::SeqCst);
            return Ok(fixture_transcript_reply(run_id.clone(), *lines));
        }
        match handle_moved_request(&self.operator, request) {
            Ok(event) => {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(event)
            }
            Err(other) => match fixture_operator_event(*other) {
                Some(event) => {
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    Ok(event)
                }
                None => Err(Box::new(Status::unimplemented("unexpected local request"))),
            },
        }
    }
}

fn fixture_coordinators() -> CoordinatorsConfigSnapshot {
    let status = CoordinatorConfigStatus::builder()
        .model("opus")
        .effort("high")
        .configured_model("opus")
        .running(true)
        .build();
    CoordinatorsConfigSnapshot {
        interactive: status.clone(),
        background: status,
    }
}

fn fixture_ci_log() -> CiJobLogExcerpt {
    CiJobLogExcerpt::builder()
        .classification(
            CiJobFailureClassification::builder()
                .verdict("infra")
                .source("live")
                .build(),
        )
        .conclusion("FAILURE")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider("buildkite")
        .url("https://buildkite.com/spinyfin/mono/builds/1")
        .build()
}

fn fixture_ci_receipt(reason: String) -> CiJobRetryReceipt {
    CiJobRetryReceipt::builder()
        .classification_verdict("infra")
        .evidence("disk full")
        .job_id("job-1")
        .job_name("bazel-build-test")
        .pr_url("https://github.com/spinyfin/mono/pull/1")
        .provider_output("retried")
        .reason(reason)
        .build()
}

/// Shared replies for dispatch, selected-product, devices, and CI fixture
/// requests so the typed API path and the older socket produce the same stdout.
fn fixture_operator_event(request: FrontendRequest) -> Option<FrontendEvent> {
    Some(match request {
        FrontendRequest::GetDispatchState => FrontendEvent::DispatchStateResult {
            paused: false,
            paused_since_epoch_s: None,
            reviews_exempt: false,
            reason: None,
            scope: None,
            origin: None,
        },
        FrontendRequest::SetDispatchPaused { paused, reason, scope } => FrontendEvent::DispatchStateResult {
            paused,
            paused_since_epoch_s: paused.then_some(1_700_000_000),
            reviews_exempt: paused && scope != Some(DispatchPauseScope::AllSpawns),
            reason: if paused { reason } else { None },
            scope: paused.then_some(scope.unwrap_or(DispatchPauseScope::NewWork)),
            origin: paused.then(|| "operator".into()),
        },
        FrontendRequest::GetAutomationState => FrontendEvent::AutomationStateResult {
            paused: false,
            paused_since_epoch_s: None,
            reason: None,
        },
        FrontendRequest::SetAutomationPaused { paused, reason } => FrontendEvent::AutomationStateResult {
            paused,
            paused_since_epoch_s: paused.then_some(1_700_000_100),
            reason: if paused { reason } else { None },
        },
        FrontendRequest::GetEngineHealth => FrontendEvent::EngineHealthResult {
            report: EngineHealthReport::builder()
                .anthropic_api_key_present(true)
                .dispatch_paused(false)
                .automation_paused(false)
                .issues(Vec::new())
                .build(),
        },
        FrontendRequest::GetDispatchFocus => FrontendEvent::DispatchFocusResult {
            focus: DispatchFocusState {
                active: false,
                targets: Vec::new(),
                held_count: 0,
                restore_error: None,
            },
        },
        FrontendRequest::UpdateDispatchFocus { action, targets } => FrontendEvent::DispatchFocusResult {
            focus: DispatchFocusState {
                active: action != DispatchFocusAction::Clear && !targets.is_empty(),
                targets: targets
                    .into_iter()
                    .map(|id| DispatchFocusTarget {
                        kind: DispatchFocusTargetKind::Project,
                        id,
                        short_id: None,
                        name: "Focus".into(),
                    })
                    .collect(),
                held_count: 2,
                restore_error: None,
            },
        },
        FrontendRequest::GetEnginePoolConfig => FrontendEvent::EnginePoolConfig {
            worker_slots: 32,
            automation_slots: 8,
            review_slots: 16,
            coordinator_model: "opus".into(),
            coordinator_effort: Some("high".into()),
            coordinators: Some(fixture_coordinators()),
        },
        FrontendRequest::GetDispatchConcurrency => FrontendEvent::DispatchConcurrencyResult {
            limit: 4,
            max: 32,
            clamped_from: None,
        },
        FrontendRequest::SetDispatchConcurrency { limit } => FrontendEvent::DispatchConcurrencyResult {
            limit: limit.min(32),
            max: 32,
            clamped_from: (limit > 32).then_some(limit),
        },
        FrontendRequest::GetConditions => FrontendEvent::ConditionsResult {
            enabled: true,
            conditions: Vec::new(),
        },
        FrontendRequest::GetStuckReport {
            minimum_age_secs,
            entered_since_epoch_s,
        } => FrontendEvent::StuckReport {
            report: StuckReport::builder()
                .generated_at_epoch_s(20)
                .minimum_age_secs(minimum_age_secs)
                .maybe_since_epoch_s(entered_since_epoch_s)
                .rows(Vec::new())
                .questions_filed(0)
                .unconverted_declared_blockers(0)
                .build(),
        },
        FrontendRequest::SetSetting {
            key,
            enabled,
            value,
            int_value,
        } => FrontendEvent::SettingSet {
            key,
            enabled: enabled.unwrap_or(false),
            value,
            int_value,
            coordinators: None,
        },
        FrontendRequest::GetSelectedProduct => FrontendEvent::SelectedProductResult {
            state: SelectedProductState::Selected {
                product_id: "prod_1".into(),
                name: "Boss".into(),
                slug: "boss".into(),
                reported_at: "2026-12-28T00:00:00Z".into(),
            },
        },
        FrontendRequest::ReadCiJobLog { .. } => FrontendEvent::CiJobLog { log: fixture_ci_log() },
        FrontendRequest::RetryCiJob { reason, .. } => FrontendEvent::CiJobRetried {
            receipt: fixture_ci_receipt(reason),
        },
        _ => return None,
    })
}

struct TestBoardRuntime {
    db: WorkDb,
    reads: Arc<AtomicUsize>,
    changes: broadcast::Sender<BoardChange>,
}

#[async_trait::async_trait]
impl BoardRuntime for TestBoardRuntime {
    async fn load_navigator_snapshot(&self, _product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>> {
        Ok(NavigatorProductSnapshot {
            revision: 1,
            cards: Vec::new(),
        })
    }

    async fn get_work_item(&self, _work_item_id: &str) -> Result<boss_protocol_client::v1::WorkItem, Box<Status>> {
        Err(Box::new(Status::not_found("not found")))
    }

    async fn list_attachments(&self, work_item_id: Option<&str>) -> Result<ListAttachmentsResponse, Box<Status>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let db = self
            .db
            .query_connection()
            .map_err(|error| Box::new(Status::internal(error.to_string())))?;
        let attachments = match work_item_id {
            Some(ref_id) => {
                let resolved = db.resolve_work_item_ref_strict(ref_id).map_err(|error| {
                    let message = error.to_string();
                    if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
                        Box::new(Status::not_found(message))
                    } else {
                        Box::new(Status::invalid_argument(message))
                    }
                })?;
                db.list_work_attachments_for_work_item(&resolved)
                    .map_err(|error| Box::new(Status::internal(error.to_string())))?
            }
            None => db
                .list_all_work_attachments()
                .map_err(|error| Box::new(Status::internal(error.to_string())))?,
        };
        Ok(ListAttachmentsResponse {
            attachments: attachments.iter().map(board_service::attachment_to_proto).collect(),
            next_offset: None,
        })
    }

    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange> {
        self.changes.subscribe()
    }
}

struct AllowAll;

impl LocalOperationAdmission for AllowAll {
    fn admit(
        &self,
        _peer_pid: Option<i32>,
        _verb: &str,
        _access: CoordinatorAccess,
        _is_read: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// The real operator services and feature-flag store behind a real
/// `ClientServer`, listening beside a frontend socket that answers
/// live-metrics reads/resets and fixture transcript/pane reads.
#[derive(bon::Builder)]
pub struct Engine {
    pub frontend: PathBuf,
    pub flags: Arc<FeatureFlagsStore>,
    /// Calls that reached the gRPC service handler.
    reads: Arc<AtomicUsize>,
    pub live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    pub retention_calls: RetentionCalls,
    /// Calls that reached the legacy `TailRunTranscript` frontend handler.
    legacy_transcripts: Arc<AtomicUsize>,
    /// Calls that reached legacy worker-inspection frontend handlers.
    legacy_inspection: Arc<AtomicUsize>,
    /// Worker-inspection requests served by the gRPC service handler.
    api_inspection_log: RequestLog,
    /// Worker-inspection requests served by the legacy frontend handler.
    legacy_inspection_log: RequestLog,
    /// Calls that reached the legacy frontend for flags, traffic, review, or merge-clicks.
    legacy_operator: Arc<AtomicUsize>,
    server: RunningServer,
    frontend_task: tokio::task::JoinHandle<()>,
}

impl Engine {
    pub async fn start(dir: &Path, db: WorkDb) -> Self {
        let frontend = dir.join("engine.sock");
        let live_metrics = Arc::new(std::sync::Mutex::new(Vec::new()));
        let legacy_transcripts = Arc::new(AtomicUsize::new(0));
        let legacy_inspection = Arc::new(AtomicUsize::new(0));
        let api_inspection_log = RequestLog::default();
        let legacy_inspection_log = RequestLog::default();
        let legacy_operator = Arc::new(AtomicUsize::new(0));
        let flags = Arc::new(FeatureFlagsStore::new(dir.join("flags.toml")));
        let operator = OperatorFixture {
            flags: flags.clone(),
            traffic: Arc::new(Mutex::new(TrafficFixture {
                split: DriverTrafficSplit {
                    claude: 100,
                    ..DriverTrafficSplit::default()
                },
                max_workers: 2,
                openrouter_max_workers: 3,
                openrouter_budget_usd: 25,
                bedrock_budget_usd: 100,
            })),
            review_drivers: Arc::new(Mutex::new(ReviewDrivers::default())),
        };
        let frontend_task = bind_fixture_frontend(
            &frontend,
            FrontendFixture::builder()
                .db(db.clone())
                .live_metrics(live_metrics.clone())
                .legacy_transcripts(legacy_transcripts.clone())
                .legacy_inspection(legacy_inspection.clone())
                .legacy_inspection_log(legacy_inspection_log.clone())
                .legacy_operator(legacy_operator.clone())
                .operator(operator.clone())
                .build(),
        )
        .await;
        let reads = Arc::new(AtomicUsize::new(0));
        let retention_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (_status_tx, status_rx) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let (changes_tx, _) = broadcast::channel(16);
        let operations = EngineOperations::builder()
            .api_inspection_log(api_inspection_log.clone())
            .reads(reads.clone())
            .live_metrics(live_metrics.clone())
            .retention_calls(retention_calls.clone())
            .operator(operator)
            .build();
        let operator = OperatorServices::new(Arc::new(
            TestRuntime::new(db.clone())
                .with_read_counter(reads.clone())
                .with_feature_flags(flags.clone())
                .with_extension(Arc::new(operations)),
        ));
        let board = Arc::new(TestBoardRuntime {
            db: db.clone(),
            reads: reads.clone(),
            changes: changes_tx,
        });
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(dir.join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(dir.join("tls"))
                        .build(),
                )
                .fixture(true)
                .auth(ClientAuthStore::open(db).unwrap())
                .flags(flags.clone())
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(status_rx)
                .board(board)
                .local_admission(Arc::new(AllowAll))
                .extra_services(vec![Arc::new(operator)])
                .build(),
        )
        .await
        .unwrap();
        Engine::builder()
            .frontend(frontend)
            .flags(flags)
            .reads(reads)
            .live_metrics(live_metrics)
            .retention_calls(retention_calls)
            .legacy_transcripts(legacy_transcripts)
            .legacy_inspection(legacy_inspection)
            .api_inspection_log(api_inspection_log)
            .legacy_inspection_log(legacy_inspection_log)
            .legacy_operator(legacy_operator)
            .server(server)
            .frontend_task(frontend_task)
            .build()
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub fn legacy_transcripts(&self) -> usize {
        self.legacy_transcripts.load(Ordering::SeqCst)
    }

    pub fn legacy_inspection(&self) -> usize {
        self.legacy_inspection.load(Ordering::SeqCst)
    }

    /// Drain the worker-inspection requests the gRPC handler has served.
    pub fn take_api_inspection_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.api_inspection_log.lock().unwrap())
    }

    /// Drain the worker-inspection requests the legacy handler has served.
    pub fn take_legacy_inspection_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.legacy_inspection_log.lock().unwrap())
    }

    pub fn legacy_operator(&self) -> usize {
        self.legacy_operator.load(Ordering::SeqCst)
    }
    pub async fn stop(self) {
        self.server.shutdown().await;
        self.frontend_task.abort();
    }
}

#[derive(Clone, bon::Builder)]
struct FrontendFixture {
    db: WorkDb,
    live_metrics: Arc<std::sync::Mutex<Vec<MetricLiveEntry>>>,
    legacy_transcripts: Arc<AtomicUsize>,
    legacy_inspection: Arc<AtomicUsize>,
    legacy_inspection_log: RequestLog,
    legacy_operator: Arc<AtomicUsize>,
    operator: OperatorFixture,
}

async fn bind_fixture_frontend(path: &Path, fixture: FrontendFixture) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let FrontendFixture {
                db,
                live_metrics,
                legacy_transcripts,
                legacy_inspection,
                legacy_inspection_log,
                legacy_operator,
                operator,
            } = fixture.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(req) = serde_json::from_str::<FrontendRequestEnvelope>(&line) else {
                        break;
                    };
                    let event = if let Some(event) = fixture_inspection_reply(&req.payload) {
                        legacy_inspection.fetch_add(1, Ordering::SeqCst);
                        legacy_inspection_log.lock().unwrap().push(format!("{:?}", req.payload));
                        event
                    } else {
                        match req.payload {
                            FrontendRequest::MetricsShowLive { name } => {
                                let entry = live_metrics
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .find(|entry| entry.name == name)
                                    .cloned();
                                FrontendEvent::MetricsShowLiveResult { entry }
                            }
                            FrontendRequest::MetricsReset { name } => {
                                let (counters_reset, gauges_reset) =
                                    reset_live_entries(&mut live_metrics.lock().unwrap(), name.as_deref());
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|duration| duration.as_millis() as i64)
                                    .unwrap_or(0);
                                match &name {
                                    Some(name) => {
                                        let _ = db.metrics_reset_one(name, now);
                                    }
                                    None => {
                                        let _ = db.metrics_reset_all(now);
                                    }
                                }
                                FrontendEvent::MetricsResetDone {
                                    name,
                                    counters_reset,
                                    gauges_reset,
                                }
                            }
                            FrontendRequest::TailRunTranscript { run_id, lines } => {
                                legacy_transcripts.fetch_add(1, Ordering::SeqCst);
                                fixture_transcript_reply(run_id, lines)
                            }
                            other => match handle_moved_request(&operator, other) {
                                Ok(event) => {
                                    legacy_operator.fetch_add(1, Ordering::SeqCst);
                                    event
                                }
                                Err(other) => match fixture_operator_event(*other) {
                                    Some(event) => {
                                        legacy_transcripts.fetch_add(1, Ordering::SeqCst);
                                        event
                                    }
                                    None => FrontendEvent::Error {
                                        message: "unexpected legacy request".into(),
                                    },
                                },
                            },
                        }
                    };
                    let reply = boss_protocol::FrontendEventEnvelope::response(req.request_id, event);
                    let mut bytes = serde_json::to_vec(&reply).unwrap();
                    bytes.push(b'\n');
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}
pub async fn bind_dummy_frontend(path: &Path) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    })
}

/// Run `bossctl --no-retry <args>` with only the given engine environment.
pub async fn bossctl(args: &[&str], env: &[(&str, &Path)]) -> std::process::Output {
    bossctl_with_home(args, env, false).await
}

pub async fn bossctl_with_home(args: &[&str], env: &[(&str, &Path)], unset_home: bool) -> std::process::Output {
    let mut cmd = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap());
    if unset_home {
        cmd.env_remove("HOME").env_remove("BOSS_RUNTIME_DIR");
    }
    for name in [
        "BOSS_SOCKET_PATH",
        "BOSS_DB_PATH",
        "BOSS_RUN_ID",
        "BOSS_ENGINE_PID_PATH",
        "BOSS_ENGINE_CONTROL_TOKEN_PATH",
    ] {
        cmd.env_remove(name);
    }
    cmd.envs(env.iter().copied());
    cmd.arg("--no-retry").args(args).kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(120), cmd.output())
        .await
        .expect("bossctl timed out")
        .unwrap()
}
