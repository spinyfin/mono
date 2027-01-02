//! Typed `boss.client.v1.RunbookService` with resumable cursor streaming,
//! `RUNBOOK_SURFACE` enforcement, and a narrow [`StepActionExecutor`] seam.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use boss_board_projection::{CatchUpPlan, NavigatorDeltaEntry, NavigatorDeltaRing, NavigatorResetReason};
use boss_engine_storage_values::runbook::{
    LocalSigningFacts as StorageLocalSigningFacts, RunbookRun, RunbookStepState as StorageStepState,
    RunbookStepSummaryInput, StepActorKind as StorageActorKind, StepEvidenceDetail, StepState as StorageState,
    summarize_runbook_steps,
};
use boss_feature_flags::FeatureFlagsStore;
use boss_protocol_client::Validate;
use boss_protocol_client::v1::*;
use boss_runbook_format::{ActKind, ActorKind, Approval, CheckKind, Runbook as ParsedRunbook};
use boss_work_db::flags::RUNBOOK_SURFACE;
use futures::StreamExt;
use futures::stream::BoxStream;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, broadcast, watch};
use tonic::{Request, Response, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass};
use crate::coordinator_service::buffered_stream_with_shutdown;
use crate::limits::ClientApiLimits;
use crate::method_policy::{AuthMode, LocalAccess, MethodPolicy, disabled_by_flag_status};
use crate::stream_gate::{RemoteStreamGate, gated_replay};

const RUNBOOK_UPDATE_CHANNEL_CAPACITY: usize = 256;
const DEFAULT_RUNBOOK_RING_CAPACITY: usize = 256;

/// Per-operation caller policies for `RunbookService`.
/// Workers are always refused ahead of these rules by `ClientAuthInterceptor`.
pub(crate) const POLICIES: &[MethodPolicy] = &[
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/WatchRunbook",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/RunCheck",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/RecordLocalSigningCheck",
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::OperatorOnly("local signing checks require a local operator"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/MarkUnverifiableStepDone",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/StartStepAgent",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/ApproveStepAction",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
    MethodPolicy {
        path: "/boss.client.v1.RunbookService/CancelStepAction",
        auth_mode: AuthMode::Standard,
        device_allowed: true,
        local_access: LocalAccess::OperatorOnly("operator access required"),
        kill_switch: Some(RUNBOOK_SURFACE.name),
    },
];

/// Authenticated caller attribution passed to [`RunbookRuntime`] and
/// [`StepActionExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunbookCaller {
    LocalOperator { pid: Option<i32> },
    PairedDevice { device_id: String },
}

/// Invalidation signal for one work item's runbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunbookChange {
    pub work_item_id: String,
}

/// Authoritative runbook state emitted by [`RunbookRuntime`].
#[derive(Debug, Clone)]
pub struct RunbookSnapshotState {
    pub snapshot: RunbookSnapshot,
}

/// Return true when `StartStepAgent` is legal from `state`.
/// Retrying from `FAILED` or `REGRESSED` lets the owner repair a token or
/// credential and ask the runner to prepare a fresh proposal.
pub fn is_start_step_agent_state_legal(state: RunbookStepState) -> bool {
    matches!(
        state,
        RunbookStepState::Ready | RunbookStepState::Failed | RunbookStepState::Regressed
    )
}

/// Narrow seam between `RunbookService` and the declarative step-action runner.
///
/// Until `runbook-step-runner` is wired (or whenever `RUNBOOK_STEP_AGENT` is
/// off), [`UnconfiguredStepActionExecutor`] omits `runbook-step-agent/1` from
/// `SessionService.Handshake` and returns `FAILED_PRECONDITION` on action RPCs.
#[async_trait::async_trait]
pub trait StepActionExecutor: Send + Sync {
    /// True when the action runner is configured and enabled. Controls
    /// advertisement of `runbook-step-agent/1` in `Handshake`.
    fn is_available(&self) -> bool {
        false
    }

    async fn start_step_agent(
        &self,
        caller: RunbookCaller,
        request: StartStepAgentRequest,
    ) -> Result<StartStepAgentResponse, Box<Status>>;

    async fn approve_step_action(
        &self,
        caller: RunbookCaller,
        request: ApproveStepActionRequest,
    ) -> Result<ApproveStepActionResponse, Box<Status>>;

    async fn cancel_step_action(
        &self,
        caller: RunbookCaller,
        request: CancelStepActionRequest,
    ) -> Result<CancelStepActionResponse, Box<Status>>;
}

/// Default executor active until `runbook-step-runner` lands or whenever
/// `RUNBOOK_STEP_AGENT` is disabled.
#[derive(Debug, Default)]
pub struct UnconfiguredStepActionExecutor;

#[async_trait::async_trait]
impl StepActionExecutor for UnconfiguredStepActionExecutor {
    fn is_available(&self) -> bool {
        false
    }

    async fn start_step_agent(
        &self,
        _caller: RunbookCaller,
        _request: StartStepAgentRequest,
    ) -> Result<StartStepAgentResponse, Box<Status>> {
        Err(Status::failed_precondition("runbook step agent is not configured").into())
    }

    async fn approve_step_action(
        &self,
        _caller: RunbookCaller,
        _request: ApproveStepActionRequest,
    ) -> Result<ApproveStepActionResponse, Box<Status>> {
        Err(Status::failed_precondition("runbook step agent is not configured").into())
    }

    async fn cancel_step_action(
        &self,
        _caller: RunbookCaller,
        _request: CancelStepActionRequest,
    ) -> Result<CancelStepActionResponse, Box<Status>> {
        Err(Status::failed_precondition("runbook step agent is not configured").into())
    }
}

/// Process-local runbook state and check provider implemented by the engine app
/// (and by test doubles). `client-grpc` does not depend on `engine/app`.
#[async_trait::async_trait]
pub trait RunbookRuntime: Send + Sync {
    async fn load_runbook_snapshot(&self, work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>>;

    async fn run_check(&self, caller: RunbookCaller, request: RunCheckRequest)
    -> Result<RunCheckResponse, Box<Status>>;

    async fn record_local_signing_check(
        &self,
        caller: RunbookCaller,
        work_item_id: &str,
        step_id: &str,
        facts: StorageLocalSigningFacts,
    ) -> Result<RecordLocalSigningCheckResponse, Box<Status>>;

    async fn mark_unverifiable_step_done(
        &self,
        caller: RunbookCaller,
        request: MarkUnverifiableStepDoneRequest,
    ) -> Result<MarkUnverifiableStepDoneResponse, Box<Status>>;

    fn subscribe_runbook_changes(&self) -> broadcast::Receiver<RunbookChange>;
}

/// Build a compact [`RunbookSummary`] from the `WorkDb` navigator projection.
pub fn summary_from_projection(projection: &boss_protocol::NavigatorRunbook) -> RunbookSummary {
    RunbookSummary {
        checked_steps: projection.checked,
        total_steps: projection.applicable_total,
        owner_actionable_steps: projection.owner_actionable_steps,
        agent_running_steps: projection.active_actions,
        awaiting_approval_steps: projection.awaiting_approval,
        next_step_label: projection.next_step_label.clone(),
        unverifiable_done_steps: projection.unverifiable_done,
        regressed_steps: projection.regressed,
        can_complete: projection.can_complete,
    }
}

/// Parse `markdown` with `boss-runbook-format` and combine it with a persisted
/// [`RunbookRun`] into a wire [`RunbookSnapshot`].
pub fn build_runbook_snapshot_from_markdown(
    run: &RunbookRun,
    markdown: &str,
    task_title: &str,
    can_complete: bool,
) -> Result<RunbookSnapshot, Box<Status>> {
    let definition = boss_runbook_format::parse(markdown).map_err(|diagnostics| {
        tracing::warn!(run_id = %run.id, ?diagnostics, "failed to parse runbook definition");
        Box::new(Status::internal("runbook definition could not be parsed"))
    })?;
    Ok(build_runbook_snapshot(run, &definition, task_title, can_complete))
}

/// Convert a persisted [`RunbookRun`] plus its parsed [`ParsedRunbook`]
/// definition into a wire [`RunbookSnapshot`], including each step's commands,
/// placeholders, and resolved host list.
pub fn build_runbook_snapshot(
    run: &RunbookRun,
    definition: &ParsedRunbook,
    task_title: &str,
    can_complete: bool,
) -> RunbookSnapshot {
    let state_by_id: HashMap<&str, &StorageStepState> = run
        .steps
        .iter()
        .filter(|step| step.active)
        .map(|step| (step.step_id.as_str(), step))
        .collect();
    let mut steps = Vec::with_capacity(definition.steps.len());
    for (ordinal, step_def) in definition.steps.iter().enumerate() {
        let Some(stored) = state_by_id.get(step_def.id.as_str()) else {
            continue;
        };
        let (actor, actor_location) = match &step_def.actor {
            ActorKind::Person { location } => (RunbookActorKind::Person, location.clone()),
            ActorKind::Agent => (RunbookActorKind::Agent, None),
            ActorKind::Either => (RunbookActorKind::Either, None),
        };
        let approval_required = step_def.act.is_some() || step_def.approval == Approval::Required;
        let check_kind = step_def
            .check
            .as_ref()
            .map(|spec| check_kind_str(spec.kind).to_owned())
            .unwrap_or_else(|| stored.check_kind.clone());
        let check_reason = step_def.check.as_ref().and_then(|spec| spec.reason.clone());
        let act_kind = step_def.act.as_ref().map(|spec| act_kind_str(spec.kind).to_owned());
        let pending_proposal_sha256 = stored
            .pending_proposal_json
            .as_deref()
            .map(|json| format!("{:x}", Sha256::digest(json.as_bytes())));
        let commands = step_def
            .commands
            .iter()
            .map(|cmd| RunbookCommandBlock {
                language: cmd.language.clone(),
                text: cmd.text.clone(),
                placeholders: cmd.placeholders.clone(),
            })
            .collect();
        steps.push(RunbookStep {
            step_id: step_def.id.clone(),
            title: step_def.title.clone(),
            ordinal: u32::try_from(ordinal).unwrap_or(u32::MAX),
            actor: actor as i32,
            actor_location,
            approval_required,
            after_step_ids: step_def.after.clone(),
            hosts: step_def.hosts.clone(),
            prose_markdown: step_def.prose.clone(),
            commands,
            placeholders: step_def.placeholders.clone(),
            check_kind,
            check_reason,
            act_kind,
            state: proto_step_state(stored.state) as i32,
            check_stale: stored.check_stale,
            last_checked_at: stored.last_checked_at.clone(),
            satisfied_at: stored.satisfied_at.clone(),
            regressed_at: stored.regressed_at.clone(),
            evidence_summary: stored.evidence_summary.clone(),
            evidence_detail: stored.evidence_detail.as_ref().map(proto_evidence_detail),
            failure_reason: stored.failure_reason.clone(),
            claim: stored.claim.as_ref().map(|claim| RunbookStepClaim {
                actor: claim.actor.clone(),
                at: claim.at.clone(),
                note: claim.note.clone(),
            }),
            handback_json: stored.handback_json.clone(),
            pending_proposal_json: stored.pending_proposal_json.clone(),
            pending_proposal_sha256,
        });
    }
    let summary = summarize_steps(&steps, can_complete);
    let title = definition
        .front_matter
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(task_title)
        .to_owned();
    RunbookSnapshot {
        run_id: run.id.clone(),
        work_item_id: run.work_item_id.clone(),
        title,
        source_kind: run.source_kind.clone(),
        source_path: run.source_path.clone(),
        definition_sha256: run.definition_sha256.clone(),
        steps,
        summary: Some(summary),
        reset_reason: ResetReason::Unspecified as i32,
    }
}

/// Compute a [`RunbookSummary`] from the ordered active wire steps.
pub fn summarize_steps(steps: &[RunbookStep], can_complete: bool) -> RunbookSummary {
    let counts = summarize_runbook_steps(steps.iter().map(|step| {
        let state = match RunbookStepState::try_from(step.state).unwrap_or(RunbookStepState::Unspecified) {
            RunbookStepState::Blocked | RunbookStepState::Unspecified => StorageState::Blocked,
            RunbookStepState::Ready => StorageState::Ready,
            RunbookStepState::AwaitingApproval => StorageState::AwaitingApproval,
            RunbookStepState::AgentRunning => StorageState::AgentRunning,
            RunbookStepState::Checking => StorageState::Checking,
            RunbookStepState::Checked => StorageState::Checked,
            RunbookStepState::Failed => StorageState::Failed,
            RunbookStepState::Regressed => StorageState::Regressed,
            RunbookStepState::UnverifiableDone => StorageState::UnverifiableDone,
        };
        let actor = match RunbookActorKind::try_from(step.actor).unwrap_or(RunbookActorKind::Unspecified) {
            RunbookActorKind::Person => StorageActorKind::Person,
            RunbookActorKind::Agent => StorageActorKind::Agent,
            RunbookActorKind::Either => StorageActorKind::Either,
            RunbookActorKind::Unspecified => StorageActorKind::Unspecified,
        };
        RunbookStepSummaryInput {
            step_id: &step.step_id,
            title: &step.title,
            state,
            check_stale: step.check_stale,
            actor,
        }
    }));
    RunbookSummary {
        checked_steps: counts.checked,
        total_steps: counts.applicable_total,
        owner_actionable_steps: counts.owner_actionable_steps,
        agent_running_steps: counts.active_actions,
        awaiting_approval_steps: counts.awaiting_approval,
        next_step_label: counts.next_step_label,
        unverifiable_done_steps: counts.unverifiable_done,
        regressed_steps: counts.regressed,
        can_complete,
    }
}

pub fn proto_step_state(state: StorageState) -> RunbookStepState {
    match state {
        StorageState::Blocked => RunbookStepState::Blocked,
        StorageState::Ready => RunbookStepState::Ready,
        StorageState::AwaitingApproval => RunbookStepState::AwaitingApproval,
        StorageState::AgentRunning => RunbookStepState::AgentRunning,
        StorageState::Checking => RunbookStepState::Checking,
        StorageState::Checked => RunbookStepState::Checked,
        StorageState::Failed => RunbookStepState::Failed,
        StorageState::Regressed => RunbookStepState::Regressed,
        StorageState::UnverifiableDone => RunbookStepState::UnverifiableDone,
    }
}

fn check_kind_str(kind: CheckKind) -> &'static str {
    match kind {
        CheckKind::EngineState => "engine_state",
        CheckKind::AscApi => "asc_api",
        CheckKind::BuildkiteApi => "buildkite_api",
        CheckKind::AppleSigningFiles => "apple_signing_files",
        CheckKind::Composite => "composite",
        CheckKind::None => "none",
    }
}

fn act_kind_str(kind: ActKind) -> &'static str {
    match kind {
        ActKind::AscCreateInternalBetaGroup => "asc.create_internal_beta_group",
        ActKind::BuildkiteUpsertPipeline => "buildkite.upsert_pipeline",
        ActKind::BuildkiteSetEnvAndCreateBuild => "buildkite.set_env_and_create_build",
    }
}

fn proto_evidence_detail(detail: &StepEvidenceDetail) -> RunbookStepEvidenceDetail {
    RunbookStepEvidenceDetail {
        signing: detail.signing.as_ref().map(|s| LocalSigningFacts {
            cert_subject_cn: s.cert_subject_cn.clone(),
            cert_team_id: s.cert_team_id.clone(),
            cert_sha1_hex: s.cert_sha1_hex.clone(),
            cert_not_after_ms: s.cert_not_after_ms,
            profile_name: s.profile_name.clone(),
            profile_uuid: s.profile_uuid.clone(),
            profile_team_id: s.profile_team_id.clone(),
            profile_app_id: s.profile_app_id.clone(),
            profile_get_task_allow: s.profile_get_task_allow,
            profile_device_count: s.profile_device_count,
            profile_cert_sha1s: s.profile_cert_sha1s.clone(),
            profile_expires_at_ms: s.profile_expires_at_ms,
        }),
        verified_build: detail.verified_build.as_ref().map(|b| RunbookVerifiedBuild {
            marketing_version: b.marketing_version.clone(),
            buildkite_build_number: b.buildkite_build_number,
            testflight_build_numbers: b.testflight_build_numbers.clone(),
        }),
    }
}

fn storage_signing_facts(facts: LocalSigningFacts) -> StorageLocalSigningFacts {
    StorageLocalSigningFacts {
        cert_subject_cn: facts.cert_subject_cn,
        cert_team_id: facts.cert_team_id,
        cert_sha1_hex: facts.cert_sha1_hex,
        cert_not_after_ms: facts.cert_not_after_ms,
        profile_name: facts.profile_name,
        profile_uuid: facts.profile_uuid,
        profile_team_id: facts.profile_team_id,
        profile_app_id: facts.profile_app_id,
        profile_get_task_allow: facts.profile_get_task_allow,
        profile_device_count: facts.profile_device_count,
        profile_cert_sha1s: facts.profile_cert_sha1s,
        profile_expires_at_ms: facts.profile_expires_at_ms,
    }
}

type RunbookDeltaMeta = Option<RunbookSummary>;
type RunbookRingDelta = NavigatorDeltaEntry<RunbookStep, RunbookDeltaMeta>;

struct RunbookRing {
    inner: NavigatorDeltaRing<RunbookStep, RunbookDeltaMeta>,
    snapshot: RunbookSnapshot,
}

impl RunbookRing {
    fn new(epoch_id: String, capacity: usize, snapshot: RunbookSnapshot) -> Self {
        let cards = steps_map(&snapshot);
        Self {
            inner: NavigatorDeltaRing::new(epoch_id, capacity, 1, cards),
            snapshot,
        }
    }

    fn apply(&mut self, next_epoch: impl FnOnce() -> String, next: RunbookSnapshot) -> Option<RunbookUpdate> {
        if snapshot_metadata_changed(&self.snapshot, &next) {
            let epoch_id = next_epoch();
            self.inner.reset(epoch_id.clone(), 1, steps_map(&next));
            self.snapshot = next.clone();
            return Some(RunbookUpdate::Reset {
                epoch_id,
                seq: 1,
                snapshot: next,
                reason: ResetReason::EpochChanged,
            });
        }
        let summary_changed = self.snapshot.summary != next.summary;
        let revision = self.inner.revision().saturating_add(1);
        match self
            .inner
            .apply_revision_with_meta(revision, steps_map(&next), next.summary.clone(), summary_changed)
        {
            Ok(Some(entry)) => {
                self.snapshot = next;
                Some(RunbookUpdate::Delta {
                    epoch_id: self.inner.epoch_id().to_owned(),
                    entry,
                })
            }
            Ok(None) => None,
            Err(_) => {
                let epoch_id = next_epoch();
                self.inner.reset(epoch_id.clone(), 1, steps_map(&next));
                self.snapshot = next.clone();
                Some(RunbookUpdate::Reset {
                    epoch_id,
                    seq: 1,
                    snapshot: next,
                    reason: ResetReason::EpochChanged,
                })
            }
        }
    }

    fn catch_up(&self, resume_cursor: Option<&Cursor>) -> Vec<RunbookFrame> {
        let resume = resume_cursor.map(|cursor| (cursor.epoch_id.as_str(), cursor.seq));
        match self.inner.catch_up(resume) {
            CatchUpPlan::Snapshot {
                epoch_id,
                revision,
                reason,
                ..
            } => snapshot_frames(&epoch_id, revision, &self.snapshot, proto_reset_reason(reason)),
            CatchUpPlan::Deltas {
                epoch_id,
                revision,
                deltas,
            } => {
                let mut frames: Vec<_> = deltas.iter().map(|entry| delta_frame(&epoch_id, entry)).collect();
                frames.push(caught_up_frame(&epoch_id, revision));
                frames
            }
        }
    }
}

fn steps_map(snapshot: &RunbookSnapshot) -> BTreeMap<String, RunbookStep> {
    snapshot
        .steps
        .iter()
        .map(|step| (step.step_id.clone(), step.clone()))
        .collect()
}

fn snapshot_metadata_changed(prev: &RunbookSnapshot, next: &RunbookSnapshot) -> bool {
    prev.run_id != next.run_id
        || prev.work_item_id != next.work_item_id
        || prev.title != next.title
        || prev.source_kind != next.source_kind
        || prev.source_path != next.source_path
        || prev.definition_sha256 != next.definition_sha256
}

fn proto_reset_reason(reason: NavigatorResetReason) -> ResetReason {
    match reason {
        NavigatorResetReason::Unspecified => ResetReason::Unspecified,
        NavigatorResetReason::EpochChanged => ResetReason::EpochChanged,
        NavigatorResetReason::CursorExpired => ResetReason::CursorExpired,
    }
}

fn snapshot_frames(
    epoch_id: &str,
    seq: u64,
    snapshot: &RunbookSnapshot,
    reset_reason: ResetReason,
) -> Vec<RunbookFrame> {
    let mut snapshot = snapshot.clone();
    snapshot.reset_reason = reset_reason as i32;
    vec![
        RunbookFrame {
            cursor: Some(Cursor {
                epoch_id: epoch_id.to_owned(),
                seq,
            }),
            body: Some(runbook_frame::Body::Snapshot(snapshot)),
        },
        caught_up_frame(epoch_id, seq),
    ]
}

fn delta_frame(epoch_id: &str, entry: &RunbookRingDelta) -> RunbookFrame {
    RunbookFrame {
        cursor: Some(Cursor {
            epoch_id: epoch_id.to_owned(),
            seq: entry.revision,
        }),
        body: Some(runbook_frame::Body::Delta(RunbookDelta {
            base_seq: entry.base_revision,
            upserted_steps: entry.upserted.clone(),
            removed_step_ids: entry.removed_root_ids.clone(),
            summary: entry.meta.clone(),
        })),
    }
}

fn caught_up_frame(epoch_id: &str, seq: u64) -> RunbookFrame {
    RunbookFrame {
        cursor: Some(Cursor {
            epoch_id: epoch_id.to_owned(),
            seq,
        }),
        body: Some(runbook_frame::Body::CaughtUp(CaughtUp {})),
    }
}

/// Live update published by [`RunbookHub`] after a watched runbook changes.
#[derive(Debug, Clone)]
pub enum RunbookUpdate {
    Delta {
        epoch_id: String,
        entry: RunbookRingDelta,
    },
    Reset {
        epoch_id: String,
        seq: u64,
        snapshot: RunbookSnapshot,
        reason: ResetReason,
    },
}

struct ItemRunbookState {
    ring: Mutex<Option<RunbookRing>>,
    refresh_lock: Mutex<()>,
    tx: broadcast::Sender<RunbookUpdate>,
}

impl ItemRunbookState {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(RUNBOOK_UPDATE_CHANNEL_CAPACITY);
        Self {
            ring: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            tx,
        }
    }
}

/// Shared per-process delta-ring hub backing `RunbookService.WatchRunbook`.
pub struct RunbookHub {
    runtime: Arc<dyn RunbookRuntime>,
    ring_capacity: usize,
    items: Mutex<HashMap<String, Arc<ItemRunbookState>>>,
    epoch_counter: AtomicU64,
    process_nonce: String,
}

impl RunbookHub {
    pub fn new(runtime: Arc<dyn RunbookRuntime>) -> Arc<Self> {
        Self::with_capacity(runtime, DEFAULT_RUNBOOK_RING_CAPACITY)
    }

    pub fn with_capacity(runtime: Arc<dyn RunbookRuntime>, ring_capacity: usize) -> Arc<Self> {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let process_nonce = format!("rb-{}-{now_nanos}", std::process::id());
        Arc::new(Self {
            runtime,
            ring_capacity,
            items: Mutex::new(HashMap::new()),
            epoch_counter: AtomicU64::new(1),
            process_nonce,
        })
    }

    pub fn runtime(&self) -> &Arc<dyn RunbookRuntime> {
        &self.runtime
    }

    #[cfg(test)]
    async fn tracked_item_count(&self) -> usize {
        self.items.lock().await.len()
    }

    fn next_epoch_id(&self) -> String {
        let seq = self.epoch_counter.fetch_add(1, Ordering::Relaxed);
        format!("{}-{seq}", self.process_nonce)
    }

    async fn subscribe_item_state(
        &self,
        work_item_id: &str,
    ) -> (Arc<ItemRunbookState>, broadcast::Receiver<RunbookUpdate>) {
        let mut items = self.items.lock().await;
        let state = items
            .entry(work_item_id.to_owned())
            .or_insert_with(|| Arc::new(ItemRunbookState::new()))
            .clone();
        // Subscribe while holding `items` so eviction cannot observe
        // `receiver_count() == 0` between lookup and `subscribe()`.
        let rx = state.tx.subscribe();
        (state, rx)
    }

    pub fn spawn_change_listener(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(50);
        const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(2);

        let hub = Arc::clone(self);
        let mut changes = self.runtime.subscribe_runbook_changes();
        tokio::spawn(async move {
            let mut pending_retries = BTreeSet::<String>::new();
            let mut retry_backoff = INITIAL_RETRY_BACKOFF;
            let retry_sleep = tokio::time::sleep(INITIAL_RETRY_BACKOFF);
            tokio::pin!(retry_sleep);
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let has_retries = !pending_retries.is_empty();
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    event = changes.recv() => {
                        let mut changed = BTreeSet::<String>::new();
                        let mut lagged = 0u64;
                        match event {
                            Ok(change) => {
                                changed.insert(change.work_item_id);
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => lagged += skipped,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                        for _ in 0..changes.len() {
                            match changes.try_recv() {
                                Ok(change) => {
                                    changed.insert(change.work_item_id);
                                }
                                Err(broadcast::error::TryRecvError::Lagged(skipped)) => lagged += skipped,
                                Err(_) => break,
                            }
                        }
                        let targets: Vec<(String, Arc<ItemRunbookState>)> = {
                            let mut items = hub.items.lock().await;
                            items.retain(|_, state| state.tx.receiver_count() > 0);
                            if lagged > 0 {
                                tracing::warn!(skipped = lagged, "runbook change notifications lagged; refreshing watched runbooks");
                                items.iter().map(|(id, state)| (id.clone(), Arc::clone(state))).collect()
                            } else {
                                changed
                                    .into_iter()
                                    .filter_map(|id| items.get(&id).map(Arc::clone).map(|state| (id, state)))
                                    .collect()
                            }
                        };
                        let was_empty = pending_retries.is_empty();
                        for (work_item_id, result) in hub.refresh_items(targets).await {
                            match result {
                                Ok(()) => {
                                    pending_retries.remove(&work_item_id);
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        work_item_id = %work_item_id,
                                        error = %error.message(),
                                        "failed to refresh runbook after change; scheduling retry"
                                    );
                                    pending_retries.insert(work_item_id);
                                }
                            }
                        }
                        if pending_retries.is_empty() {
                            retry_backoff = INITIAL_RETRY_BACKOFF;
                        } else if was_empty {
                            retry_sleep.as_mut().reset(tokio::time::Instant::now() + retry_backoff);
                        }
                    }
                    _ = &mut retry_sleep, if has_retries => {
                        let targets: Vec<(String, Arc<ItemRunbookState>)> = {
                            let items = hub.items.lock().await;
                            pending_retries
                                .iter()
                                .filter_map(|id| items.get(id).map(|state| (id.clone(), Arc::clone(state))))
                                .filter(|(_, state)| state.tx.receiver_count() > 0)
                                .collect()
                        };
                        let mut still_failing = BTreeSet::new();
                        for (work_item_id, result) in hub.refresh_items(targets).await {
                            if let Err(error) = result {
                                tracing::warn!(
                                    work_item_id = %work_item_id,
                                    error = %error.message(),
                                    retry_in_ms = retry_backoff.as_millis() as u64,
                                    "retry refreshing runbook failed"
                                );
                                still_failing.insert(work_item_id);
                            }
                        }
                        pending_retries = still_failing;
                        if pending_retries.is_empty() {
                            retry_backoff = INITIAL_RETRY_BACKOFF;
                        } else {
                            retry_backoff = (retry_backoff * 2).min(MAX_RETRY_BACKOFF);
                            retry_sleep.as_mut().reset(tokio::time::Instant::now() + retry_backoff);
                        }
                    }
                }
            }
        })
    }

    async fn refresh_items(
        &self,
        targets: Vec<(String, Arc<ItemRunbookState>)>,
    ) -> Vec<(String, Result<(), Box<Status>>)> {
        futures::future::join_all(targets.into_iter().map(|(work_item_id, state)| async move {
            let result = self.refresh_locked(&work_item_id, &state).await;
            (work_item_id, result)
        }))
        .await
    }

    async fn remove_if_uninitialized(&self, work_item_id: &str, state: &Arc<ItemRunbookState>) {
        let mut items = self.items.lock().await;
        if let Some(entry) = items.get(work_item_id)
            && Arc::ptr_eq(entry, state)
            && entry.tx.receiver_count() == 0
            && entry.refresh_lock.try_lock().is_ok()
            && entry.ring.try_lock().is_ok_and(|ring| ring.is_none())
        {
            items.remove(work_item_id);
        }
    }

    async fn refresh_locked(&self, work_item_id: &str, state: &Arc<ItemRunbookState>) -> Result<(), Box<Status>> {
        let _guard = state.refresh_lock.lock().await;
        self.load_and_apply(work_item_id, state).await
    }

    async fn load_and_apply(&self, work_item_id: &str, state: &Arc<ItemRunbookState>) -> Result<(), Box<Status>> {
        let loaded = self.runtime.load_runbook_snapshot(work_item_id).await?;
        let mut ring_guard = state.ring.lock().await;
        match ring_guard.as_mut() {
            None => {
                let epoch_id = self.next_epoch_id();
                let snapshot = loaded.snapshot;
                let ring = RunbookRing::new(epoch_id.clone(), self.ring_capacity, snapshot.clone());
                *ring_guard = Some(ring);
                let _ = state.tx.send(RunbookUpdate::Reset {
                    epoch_id,
                    seq: 1,
                    snapshot,
                    reason: ResetReason::Unspecified,
                });
            }
            Some(ring) => {
                if let Some(update) = ring.apply(|| self.next_epoch_id(), loaded.snapshot) {
                    let _ = state.tx.send(update);
                }
            }
        }
        Ok(())
    }

    /// Subscribe to live updates for `work_item_id` and return catch-up frames
    /// for the optional resume cursor.
    pub async fn subscribe_and_catch_up(
        &self,
        work_item_id: &str,
        resume_cursor: Option<Cursor>,
    ) -> Result<(Vec<RunbookFrame>, broadcast::Receiver<RunbookUpdate>), Box<Status>> {
        let (state, rx) = self.subscribe_item_state(work_item_id).await;
        let refresh_guard = state.refresh_lock.lock().await;
        if let Err(error) = self.load_and_apply(work_item_id, &state).await {
            drop(refresh_guard);
            drop(rx);
            self.remove_if_uninitialized(work_item_id, &state).await;
            return Err(error);
        }
        let ring_guard = state.ring.lock().await;
        let ring = ring_guard
            .as_ref()
            .expect("load_and_apply must initialize the runbook delta ring");
        Ok((ring.catch_up(resume_cursor.as_ref()), rx))
    }

    async fn catch_up_from_ring(
        &self,
        work_item_id: &str,
        resume_cursor: Option<Cursor>,
    ) -> Result<Vec<RunbookFrame>, Box<Status>> {
        let (state, _rx) = self.subscribe_item_state(work_item_id).await;
        let refresh_guard = state.refresh_lock.lock().await;
        if state.ring.lock().await.is_none()
            && let Err(error) = self.load_and_apply(work_item_id, &state).await
        {
            drop(refresh_guard);
            drop(_rx);
            self.remove_if_uninitialized(work_item_id, &state).await;
            return Err(error);
        }
        let ring_guard = state.ring.lock().await;
        let ring = ring_guard.as_ref().expect("runbook delta ring must be initialized");
        Ok(ring.catch_up(resume_cursor.as_ref()))
    }
}

#[derive(Default)]
struct StreamCursor {
    epoch_id: String,
    seq: u64,
}

impl StreamCursor {
    fn observe(&mut self, frame: &RunbookFrame) {
        if let Some(cursor) = &frame.cursor {
            self.epoch_id = cursor.epoch_id.clone();
            self.seq = cursor.seq;
        }
    }

    fn as_cursor(&self) -> Option<Cursor> {
        if self.epoch_id.is_empty() {
            None
        } else {
            Some(Cursor {
                epoch_id: self.epoch_id.clone(),
                seq: self.seq,
            })
        }
    }
}

fn skip_queued_reset(cursor: &StreamCursor, epoch_id: &str, seq: u64) -> bool {
    epoch_id == cursor.epoch_id && seq <= cursor.seq
}

fn catch_up_on_epoch_mismatch(cursor: &StreamCursor, epoch_id: &str) -> bool {
    !cursor.epoch_id.is_empty() && epoch_id != cursor.epoch_id
}

enum WatchEvent {
    Shutdown,
    Interrupt,
    FlagChanged(Result<(), watch::error::RecvError>),
    Update(Box<Result<RunbookUpdate, broadcast::error::RecvError>>),
}

#[derive(Clone)]
pub(crate) struct Runbooks {
    pub auth: ClientAuthInterceptor,
    pub hub: Option<Arc<RunbookHub>>,
    pub step_actions: Arc<dyn StepActionExecutor>,
    pub shutdown: watch::Receiver<bool>,
}

impl Runbooks {
    fn ensure_surface_enabled(&self) -> Result<(), Box<Status>> {
        if !self.auth.flags.is_enabled(&RUNBOOK_SURFACE) {
            return Err(disabled_by_flag_status(RUNBOOK_SURFACE.name).into());
        }
        Ok(())
    }

    fn hub(&self) -> Result<&Arc<RunbookHub>, Box<Status>> {
        self.hub
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("runbook runtime is not configured").into())
    }

    fn runbook_caller(caller: CallerIdentity) -> Result<RunbookCaller, Box<Status>> {
        match caller {
            CallerIdentity::RemotePairedDevice(device) => Ok(RunbookCaller::PairedDevice {
                device_id: device.device_id,
            }),
            CallerIdentity::LocalUnix {
                credentials,
                peer_class: LocalPeerClass::Operator,
            } => Ok(RunbookCaller::LocalOperator { pid: credentials.pid }),
            _ => Err(Status::permission_denied("operator access required").into()),
        }
    }

    fn require_local_operator(caller: CallerIdentity) -> Result<RunbookCaller, Box<Status>> {
        match caller {
            CallerIdentity::LocalUnix {
                credentials,
                peer_class: LocalPeerClass::Operator,
            } => Ok(RunbookCaller::LocalOperator { pid: credentials.pid }),
            CallerIdentity::RemotePairedDevice(_) | CallerIdentity::Pairing => {
                Err(Status::permission_denied("this operation is not available to paired devices").into())
            }
            CallerIdentity::LocalUnix { .. } => {
                Err(Status::permission_denied("local signing checks require a local operator").into())
            }
        }
    }
}

fn check_runbook_surface_flag(flags: &FeatureFlagsStore) -> Result<(), Box<Status>> {
    if !flags.is_enabled(&RUNBOOK_SURFACE) {
        return Err(disabled_by_flag_status(RUNBOOK_SURFACE.name).into());
    }
    Ok(())
}

#[tonic::async_trait]
impl runbook_service_server::RunbookService for Runbooks {
    type WatchRunbookStream = BoxStream<'static, Result<RunbookFrame, Status>>;

    async fn watch_runbook(
        &self,
        mut request: Request<WatchRunbookRequest>,
    ) -> Result<Response<Self::WatchRunbookStream>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let mut gate = RemoteStreamGate::open(&self.auth, caller).map_err(|error| *error)?;
        let input = request.into_inner();
        let hub = Arc::clone(self.hub().map_err(|error| *error)?);
        let work_item_id = input.work_item_id;
        let (catch_up, mut updates) = hub
            .subscribe_and_catch_up(&work_item_id, input.resume_cursor)
            .await
            .map_err(|error| *error)?;
        let mut cursor_state = StreamCursor::default();
        for frame in &catch_up {
            cursor_state.observe(frame);
        }
        let mut shutdown = self.shutdown.clone();
        let buffer_shutdown = shutdown.clone();
        let flags = self.auth.flags.clone();
        let mut surface_watch = flags.subscribe(RUNBOOK_SURFACE.name);
        let catch_up_stream = gated_replay(catch_up, gate.clone(), shutdown.clone());
        let stream_flags = flags.clone();
        let live_stream = async_stream::try_stream! {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                gate.check().map_err(|error| *error)?;
                check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                let event = tokio::select! {
                    biased;
                    _ = shutdown.changed() => WatchEvent::Shutdown,
                    _ = gate.interrupted() => WatchEvent::Interrupt,
                    changed = async {
                        match &mut surface_watch {
                            Some(rx) => rx.changed().await,
                            None => std::future::pending().await,
                        }
                    } => WatchEvent::FlagChanged(changed),
                    update = updates.recv() => WatchEvent::Update(Box::new(update)),
                };
                match event {
                    WatchEvent::Shutdown => break,
                    WatchEvent::Interrupt => {}
                    WatchEvent::FlagChanged(Err(_)) => {
                        surface_watch = None;
                    }
                    WatchEvent::FlagChanged(Ok(())) => {
                        check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                    }
                    WatchEvent::Update(update) => match *update {
                        Ok(RunbookUpdate::Delta { epoch_id, entry }) => {
                            if epoch_id != cursor_state.epoch_id || entry.revision <= cursor_state.seq {
                                continue;
                            }
                            if entry.base_revision != cursor_state.seq {
                                let frames = hub
                                    .catch_up_from_ring(&work_item_id, cursor_state.as_cursor())
                                    .await
                                    .map_err(|error| *error)?;
                                for frame in frames {
                                    cursor_state.observe(&frame);
                                    gate.check().map_err(|error| *error)?;
                                    check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                                    yield frame;
                                }
                                continue;
                            }
                            let frame = delta_frame(&epoch_id, &entry);
                            cursor_state.observe(&frame);
                            yield frame;
                        }
                        Ok(RunbookUpdate::Reset { epoch_id, seq, snapshot, reason }) => {
                            if skip_queued_reset(&cursor_state, &epoch_id, seq) {
                                continue;
                            }
                            if catch_up_on_epoch_mismatch(&cursor_state, &epoch_id) {
                                let frames = hub
                                    .catch_up_from_ring(&work_item_id, cursor_state.as_cursor())
                                    .await
                                    .map_err(|error| *error)?;
                                for frame in frames {
                                    cursor_state.observe(&frame);
                                    gate.check().map_err(|error| *error)?;
                                    check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                                    yield frame;
                                }
                                continue;
                            }
                            let frames = snapshot_frames(&epoch_id, seq, &snapshot, reason);
                            for frame in frames {
                                cursor_state.observe(&frame);
                                gate.check().map_err(|error| *error)?;
                                check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                                yield frame;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let frames = hub
                                .catch_up_from_ring(&work_item_id, cursor_state.as_cursor())
                                .await
                                .map_err(|error| *error)?;
                            for frame in frames {
                                cursor_state.observe(&frame);
                                gate.check().map_err(|error| *error)?;
                                check_runbook_surface_flag(&stream_flags).map_err(|error| *error)?;
                                yield frame;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            Err(Status::unavailable("the runbook stream is no longer running"))?;
                        }
                    },
                }
            }
        };
        let buffered_live: BoxStream<'static, Result<RunbookFrame, Status>> =
            if let Some(limits) = ClientApiLimits::for_flags(&flags) {
                buffered_stream_with_shutdown(
                    Box::pin(live_stream),
                    limits.stream_buffer_capacity,
                    flags,
                    buffer_shutdown,
                )
            } else {
                Box::pin(live_stream)
            };
        Ok(Response::new(catch_up_stream.chain(buffered_live).boxed()))
    }

    async fn run_check(&self, mut request: Request<RunCheckRequest>) -> Result<Response<RunCheckResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .run_check(caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn record_local_signing_check(
        &self,
        mut request: Request<RecordLocalSigningCheckRequest>,
    ) -> Result<Response<RecordLocalSigningCheckResponse>, Status> {
        let caller = self
            .auth
            .authorize(&mut request, false, false)
            .map_err(|error| *error)?;
        let caller = Self::require_local_operator(caller).map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        let input = request.into_inner();
        let facts = input.facts.ok_or_else(|| Status::invalid_argument("missing facts"))?;
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .record_local_signing_check(
                caller,
                &input.work_item_id,
                &input.step_id,
                storage_signing_facts(facts),
            )
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn mark_unverifiable_step_done(
        &self,
        mut request: Request<MarkUnverifiableStepDoneRequest>,
    ) -> Result<Response<MarkUnverifiableStepDoneResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let response = self
            .hub()
            .map_err(|error| *error)?
            .runtime()
            .mark_unverifiable_step_done(caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn start_step_agent(
        &self,
        mut request: Request<StartStepAgentRequest>,
    ) -> Result<Response<StartStepAgentResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let input = request.into_inner();
        if let Some(hub) = &self.hub {
            let state = hub
                .runtime()
                .load_runbook_snapshot(&input.work_item_id)
                .await
                .map_err(|e| *e)?;
            let Some(step) = state.snapshot.steps.iter().find(|s| s.step_id == input.step_id) else {
                return Err(Status::not_found(format!("unknown step {}", input.step_id)));
            };
            if self.step_actions.is_available() {
                let current = RunbookStepState::try_from(step.state).unwrap_or(RunbookStepState::Unspecified);
                if !is_start_step_agent_state_legal(current) {
                    return Err(Status::failed_precondition(format!(
                        "cannot start step agent for `{}` from state {:?}",
                        input.step_id, current
                    )));
                }
            }
        }
        let response = self
            .step_actions
            .start_step_agent(caller, input)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn approve_step_action(
        &self,
        mut request: Request<ApproveStepActionRequest>,
    ) -> Result<Response<ApproveStepActionResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let response = self
            .step_actions
            .approve_step_action(caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }

    async fn cancel_step_action(
        &self,
        mut request: Request<CancelStepActionRequest>,
    ) -> Result<Response<CancelStepActionResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        self.ensure_surface_enabled().map_err(|error| *error)?;
        crate::session_service::touch_caller(&self.auth.store, &caller, None)
            .await
            .map_err(|error| *error)?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let response = self
            .step_actions
            .cancel_step_action(caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    struct FailRuntime {
        tx: broadcast::Sender<RunbookChange>,
    }

    impl FailRuntime {
        fn new() -> Arc<Self> {
            let (tx, _) = broadcast::channel(16);
            Arc::new(Self { tx })
        }
    }

    #[async_trait::async_trait]
    impl RunbookRuntime for FailRuntime {
        async fn load_runbook_snapshot(&self, work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>> {
            Err(Box::new(Status::not_found(format!("no runbook for {work_item_id}"))))
        }

        async fn run_check(
            &self,
            _caller: RunbookCaller,
            _request: RunCheckRequest,
        ) -> Result<RunCheckResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        async fn record_local_signing_check(
            &self,
            _caller: RunbookCaller,
            _work_item_id: &str,
            _step_id: &str,
            _facts: StorageLocalSigningFacts,
        ) -> Result<RecordLocalSigningCheckResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        async fn mark_unverifiable_step_done(
            &self,
            _caller: RunbookCaller,
            _request: MarkUnverifiableStepDoneRequest,
        ) -> Result<MarkUnverifiableStepDoneResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        fn subscribe_runbook_changes(&self) -> broadcast::Receiver<RunbookChange> {
            self.tx.subscribe()
        }
    }

    struct SeededRuntime {
        snapshot: StdMutex<RunbookSnapshot>,
        tx: broadcast::Sender<RunbookChange>,
    }

    impl SeededRuntime {
        fn new(snapshot: RunbookSnapshot) -> Arc<Self> {
            let (tx, _) = broadcast::channel(16);
            Arc::new(Self {
                snapshot: StdMutex::new(snapshot),
                tx,
            })
        }

        fn emit(&self, work_item_id: &str) {
            let _ = self.tx.send(RunbookChange {
                work_item_id: work_item_id.to_owned(),
            });
        }
    }

    #[async_trait::async_trait]
    impl RunbookRuntime for SeededRuntime {
        async fn load_runbook_snapshot(&self, _work_item_id: &str) -> Result<RunbookSnapshotState, Box<Status>> {
            Ok(RunbookSnapshotState {
                snapshot: self.snapshot.lock().unwrap().clone(),
            })
        }

        async fn run_check(
            &self,
            _caller: RunbookCaller,
            _request: RunCheckRequest,
        ) -> Result<RunCheckResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        async fn record_local_signing_check(
            &self,
            _caller: RunbookCaller,
            _work_item_id: &str,
            _step_id: &str,
            _facts: StorageLocalSigningFacts,
        ) -> Result<RecordLocalSigningCheckResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        async fn mark_unverifiable_step_done(
            &self,
            _caller: RunbookCaller,
            _request: MarkUnverifiableStepDoneRequest,
        ) -> Result<MarkUnverifiableStepDoneResponse, Box<Status>> {
            Err(Box::new(Status::unimplemented("unused")))
        }

        fn subscribe_runbook_changes(&self) -> broadcast::Receiver<RunbookChange> {
            self.tx.subscribe()
        }
    }

    fn sample_snapshot(work_item_id: &str) -> RunbookSnapshot {
        RunbookSnapshot {
            run_id: "rbr_1".into(),
            work_item_id: work_item_id.to_owned(),
            title: "Sample".into(),
            source_kind: "inline_description".into(),
            definition_sha256: "def-v1".into(),
            summary: Some(RunbookSummary::default()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn failed_first_load_drops_uninitialized_hub_entry() {
        let hub = RunbookHub::new(FailRuntime::new());
        let err = hub.subscribe_and_catch_up("task_missing", None).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        assert_eq!(hub.tracked_item_count().await, 0);
    }

    #[tokio::test]
    async fn unwatched_hub_entries_are_evicted_on_change() {
        let runtime = SeededRuntime::new(sample_snapshot("task_1"));
        let hub = RunbookHub::new(runtime.clone());
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        hub.spawn_change_listener(shutdown_rx);
        let (_frames, rx) = hub.subscribe_and_catch_up("task_1", None).await.unwrap();
        assert_eq!(hub.tracked_item_count().await, 1);
        drop(rx);
        runtime.emit("task_1");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if hub.tracked_item_count().await == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unwatched hub entry should be evicted");
    }

    #[tokio::test]
    async fn eviction_for_other_item_does_not_orphan_subscribing_stream() {
        let runtime = SeededRuntime::new(sample_snapshot("task_1"));
        let hub = RunbookHub::new(runtime.clone());
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        hub.spawn_change_listener(shutdown_rx);

        // Pre-populate task_1 and hold its refresh_lock so subscribe_and_catch_up
        // blocks between lookup/subscribe and its first load_and_apply.
        let (state, temp_rx) = hub.subscribe_item_state("task_1").await;
        let held_guard = state.refresh_lock.lock().await;
        drop(temp_rx);

        let hub_for_sub = Arc::clone(&hub);
        let sub_task = tokio::spawn(async move { hub_for_sub.subscribe_and_catch_up("task_1", None).await });
        tokio::task::yield_now().await;

        // Trigger eviction sweep via a change for a different work item while
        // sub_task is waiting on refresh_lock.
        runtime.emit("task_other");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            hub.tracked_item_count().await,
            1,
            "entry with a pending subscriber must not be evicted"
        );

        drop(held_guard);
        let (_frames, mut rx) = sub_task.await.unwrap().unwrap();

        // Update the snapshot and confirm the stream still receives updates.
        let mut updated = sample_snapshot("task_1");
        updated.definition_sha256 = "def-v2".into();
        *runtime.snapshot.lock().unwrap() = updated;
        runtime.emit("task_1");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await.unwrap() {
                    RunbookUpdate::Reset { snapshot, .. } if snapshot.definition_sha256 == "def-v2" => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("stream should still receive later updates after concurrent eviction sweep");
    }

    #[test]
    fn skip_queued_reset_covers_same_epoch_and_older_seq() {
        let cursor = StreamCursor {
            epoch_id: "e1".into(),
            seq: 5,
        };
        assert!(skip_queued_reset(&cursor, "e1", 5));
        assert!(skip_queued_reset(&cursor, "e1", 1));
        assert!(!skip_queued_reset(&cursor, "e1", 6));
        assert!(!skip_queued_reset(&cursor, "e2", 1));
        assert!(catch_up_on_epoch_mismatch(&cursor, "e2"));
        assert!(!catch_up_on_epoch_mismatch(&cursor, "e1"));
        assert!(!catch_up_on_epoch_mismatch(&StreamCursor::default(), "e2"));
    }
}
