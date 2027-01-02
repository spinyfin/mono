//! Typed `boss.client.v1.RunbookService` with resumable cursor streaming,
//! `RUNBOOK_SURFACE` enforcement, and a narrow [`StepActionExecutor`] seam.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use boss_engine_storage_values::runbook::{
    LocalSigningFacts as StorageLocalSigningFacts, RunbookRun, RunbookStepState as StorageStepState,
    StepEvidenceDetail, StepState as StorageState,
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
    let next_step_label = if projection.awaiting_approval > 0 {
        format!("{} awaiting approval", projection.awaiting_approval)
    } else if projection.regressed > 0 {
        format!("{} regressed", projection.regressed)
    } else if projection.active_actions > 0 {
        format!("{} running", projection.active_actions)
    } else if projection.applicable_total > 0
        && projection.checked + projection.unverifiable_done == projection.applicable_total
    {
        if projection.can_complete {
            "Ready to complete".to_owned()
        } else {
            "All steps verified".to_owned()
        }
    } else {
        let remaining = projection
            .applicable_total
            .saturating_sub(projection.checked + projection.unverifiable_done);
        if remaining > 0 {
            format!("{remaining} remaining")
        } else {
            String::new()
        }
    };
    let owner_actionable_steps = projection.awaiting_approval + projection.regressed;
    RunbookSummary {
        checked_steps: projection.checked,
        total_steps: projection.applicable_total,
        owner_actionable_steps,
        agent_running_steps: projection.active_actions,
        awaiting_approval_steps: projection.awaiting_approval,
        next_step_label,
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
    let mut checked_steps = 0u32;
    let mut unverifiable_done_steps = 0u32;
    let mut owner_actionable_steps = 0u32;
    let mut agent_running_steps = 0u32;
    let mut awaiting_approval_steps = 0u32;
    let mut regressed_steps = 0u32;

    for step in steps {
        let state = RunbookStepState::try_from(step.state).unwrap_or(RunbookStepState::Unspecified);
        let actor = RunbookActorKind::try_from(step.actor).unwrap_or(RunbookActorKind::Unspecified);
        match state {
            RunbookStepState::Checked if !step.check_stale => checked_steps += 1,
            RunbookStepState::UnverifiableDone if !step.check_stale => unverifiable_done_steps += 1,
            RunbookStepState::AwaitingApproval => {
                awaiting_approval_steps += 1;
                owner_actionable_steps += 1;
            }
            RunbookStepState::Regressed => {
                regressed_steps += 1;
                owner_actionable_steps += 1;
            }
            RunbookStepState::Failed => owner_actionable_steps += 1,
            RunbookStepState::Ready if matches!(actor, RunbookActorKind::Person | RunbookActorKind::Either) => {
                owner_actionable_steps += 1;
            }
            RunbookStepState::AgentRunning => agent_running_steps += 1,
            _ => {}
        }
    }

    let next_step_label = pick_next_step_label(steps);
    RunbookSummary {
        checked_steps,
        total_steps: u32::try_from(steps.len()).unwrap_or(u32::MAX),
        owner_actionable_steps,
        agent_running_steps,
        awaiting_approval_steps,
        next_step_label,
        unverifiable_done_steps,
        regressed_steps,
        can_complete,
    }
}

fn pick_next_step_label(steps: &[RunbookStep]) -> String {
    let pick = |predicate: &dyn Fn(&RunbookStep, RunbookStepState, RunbookActorKind) -> bool| -> Option<&RunbookStep> {
        steps.iter().find(|step| {
            let state = RunbookStepState::try_from(step.state).unwrap_or(RunbookStepState::Unspecified);
            let actor = RunbookActorKind::try_from(step.actor).unwrap_or(RunbookActorKind::Unspecified);
            predicate(step, state, actor)
        })
    };
    let next = pick(&|_, s, _| s == RunbookStepState::AwaitingApproval)
        .or_else(|| pick(&|_, s, _| s == RunbookStepState::Regressed))
        .or_else(|| pick(&|_, s, _| s == RunbookStepState::Failed))
        .or_else(|| pick(&|_, s, a| s == RunbookStepState::Ready && a != RunbookActorKind::Agent))
        .or_else(|| pick(&|_, s, a| s == RunbookStepState::Ready && a == RunbookActorKind::Agent))
        .or_else(|| pick(&|_, s, _| s == RunbookStepState::AgentRunning))
        .or_else(|| pick(&|_, s, _| s == RunbookStepState::Checking))
        .or_else(|| pick(&|_, s, _| s == RunbookStepState::Blocked));
    next.map(|step| format!("{}: {}", step.step_id, step.title))
        .unwrap_or_default()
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

#[derive(Debug, Clone)]
struct DeltaEntry {
    base_seq: u64,
    seq: u64,
    upserted_steps: Vec<RunbookStep>,
    removed_step_ids: Vec<String>,
    summary: Option<RunbookSummary>,
}

struct RunbookRing {
    epoch_id: String,
    seq: u64,
    snapshot: RunbookSnapshot,
    deltas: VecDeque<DeltaEntry>,
    capacity: usize,
}

impl RunbookRing {
    fn new(epoch_id: String, capacity: usize, snapshot: RunbookSnapshot) -> Self {
        Self {
            epoch_id,
            seq: 1,
            snapshot,
            deltas: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn apply(&mut self, next_epoch: impl FnOnce() -> String, next: RunbookSnapshot) -> Option<RunbookUpdate> {
        if snapshot_metadata_changed(&self.snapshot, &next) {
            let epoch_id = next_epoch();
            self.epoch_id = epoch_id.clone();
            self.seq = 1;
            self.snapshot = next.clone();
            self.deltas.clear();
            return Some(RunbookUpdate::Reset {
                epoch_id,
                seq: 1,
                snapshot: next,
                reason: ResetReason::EpochChanged,
            });
        }
        let delta = diff_steps(&self.snapshot, &next, self.seq);
        if delta.is_none() && self.snapshot.summary == next.summary {
            return None;
        }
        let (upserted_steps, removed_step_ids) = delta.unwrap_or_default();
        let base_seq = self.seq;
        let seq = base_seq.saturating_add(1);
        let entry = DeltaEntry {
            base_seq,
            seq,
            upserted_steps,
            removed_step_ids,
            summary: next.summary.clone(),
        };
        self.seq = seq;
        self.snapshot = next;
        if self.deltas.len() >= self.capacity {
            self.deltas.pop_front();
        }
        self.deltas.push_back(entry.clone());
        Some(RunbookUpdate::Delta {
            epoch_id: self.epoch_id.clone(),
            entry,
        })
    }

    fn catch_up(&self, resume_cursor: Option<&Cursor>) -> Vec<RunbookFrame> {
        let Some(cursor) = resume_cursor else {
            return snapshot_frames(&self.epoch_id, self.seq, &self.snapshot, ResetReason::Unspecified);
        };
        if cursor.epoch_id != self.epoch_id {
            return snapshot_frames(&self.epoch_id, self.seq, &self.snapshot, ResetReason::EpochChanged);
        }
        if cursor.seq == self.seq {
            return vec![caught_up_frame(&self.epoch_id, self.seq)];
        }
        if cursor.seq > self.seq {
            return snapshot_frames(&self.epoch_id, self.seq, &self.snapshot, ResetReason::EpochChanged);
        }
        let oldest_base = self.deltas.front().map(|d| d.base_seq);
        let Some(oldest_base) = oldest_base else {
            return snapshot_frames(&self.epoch_id, self.seq, &self.snapshot, ResetReason::CursorExpired);
        };
        if cursor.seq < oldest_base {
            return snapshot_frames(&self.epoch_id, self.seq, &self.snapshot, ResetReason::CursorExpired);
        }
        let mut frames = Vec::new();
        for entry in self.deltas.iter().filter(|entry| entry.base_seq >= cursor.seq) {
            frames.push(delta_frame(&self.epoch_id, entry));
        }
        frames.push(caught_up_frame(&self.epoch_id, self.seq));
        frames
    }
}

fn snapshot_metadata_changed(prev: &RunbookSnapshot, next: &RunbookSnapshot) -> bool {
    prev.run_id != next.run_id
        || prev.work_item_id != next.work_item_id
        || prev.title != next.title
        || prev.source_kind != next.source_kind
        || prev.source_path != next.source_path
        || prev.definition_sha256 != next.definition_sha256
}

fn diff_steps(
    prev: &RunbookSnapshot,
    next: &RunbookSnapshot,
    _base_seq: u64,
) -> Option<(Vec<RunbookStep>, Vec<String>)> {
    let prev_map: BTreeMap<&str, &RunbookStep> = prev.steps.iter().map(|s| (s.step_id.as_str(), s)).collect();
    let next_ids: BTreeSet<&str> = next.steps.iter().map(|s| s.step_id.as_str()).collect();
    let mut upserted = Vec::new();
    for step in &next.steps {
        if prev_map.get(step.step_id.as_str()).copied() != Some(step) {
            upserted.push(step.clone());
        }
    }
    let removed: Vec<String> = prev_map
        .keys()
        .filter(|id| !next_ids.contains(*id))
        .map(|id| (*id).to_owned())
        .collect();
    if upserted.is_empty() && removed.is_empty() {
        None
    } else {
        Some((upserted, removed))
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

fn delta_frame(epoch_id: &str, entry: &DeltaEntry) -> RunbookFrame {
    RunbookFrame {
        cursor: Some(Cursor {
            epoch_id: epoch_id.to_owned(),
            seq: entry.seq,
        }),
        body: Some(runbook_frame::Body::Delta(RunbookDelta {
            base_seq: entry.base_seq,
            upserted_steps: entry.upserted_steps.clone(),
            removed_step_ids: entry.removed_step_ids.clone(),
            summary: entry.summary.clone(),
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

#[derive(Debug, Clone)]
enum RunbookUpdate {
    Delta {
        epoch_id: String,
        entry: DeltaEntry,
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

    fn next_epoch_id(&self) -> String {
        let seq = self.epoch_counter.fetch_add(1, Ordering::Relaxed);
        format!("{}-{seq}", self.process_nonce)
    }

    async fn item_state(&self, work_item_id: &str) -> Arc<ItemRunbookState> {
        let mut items = self.items.lock().await;
        items
            .entry(work_item_id.to_owned())
            .or_insert_with(|| Arc::new(ItemRunbookState::new()))
            .clone()
    }

    pub fn spawn_change_listener(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let hub = Arc::clone(self);
        let mut changes = self.runtime.subscribe_runbook_changes();
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => break,
                    event = changes.recv() => {
                        match event {
                            Ok(change) => {
                                let state = hub.items.lock().await.get(&change.work_item_id).cloned();
                                if let Some(state) = state {
                                    let _ = hub.refresh_locked(&change.work_item_id, &state).await;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(skipped, "runbook change notifications lagged; refreshing watched runbooks");
                                let tracked: Vec<(String, Arc<ItemRunbookState>)> = {
                                    let items = hub.items.lock().await;
                                    items.iter().map(|(id, state)| (id.clone(), Arc::clone(state))).collect()
                                };
                                for (id, state) in tracked {
                                    let _ = hub.refresh_locked(&id, &state).await;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        })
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

    async fn subscribe_and_catch_up(
        &self,
        work_item_id: &str,
        resume_cursor: Option<Cursor>,
    ) -> Result<(Vec<RunbookFrame>, broadcast::Receiver<RunbookUpdate>), Box<Status>> {
        let state = self.item_state(work_item_id).await;
        let _refresh_guard = state.refresh_lock.lock().await;
        let rx = state.tx.subscribe();
        self.load_and_apply(work_item_id, &state).await?;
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
        let state = self.item_state(work_item_id).await;
        let _refresh_guard = state.refresh_lock.lock().await;
        if state.ring.lock().await.is_none() {
            self.load_and_apply(work_item_id, &state).await?;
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
                            if epoch_id != cursor_state.epoch_id || entry.seq <= cursor_state.seq {
                                continue;
                            }
                            if entry.base_seq != cursor_state.seq {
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
                            if epoch_id == cursor_state.epoch_id && seq == cursor_state.seq {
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
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let input = request.into_inner();
        if self.step_actions.is_available()
            && let Some(hub) = &self.hub
        {
            let state = hub
                .runtime()
                .load_runbook_snapshot(&input.work_item_id)
                .await
                .map_err(|e| *e)?;
            if let Some(step) = state.snapshot.steps.iter().find(|s| s.step_id == input.step_id) {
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
        let caller = Self::runbook_caller(caller).map_err(|error| *error)?;
        let response = self
            .step_actions
            .cancel_step_action(caller, request.into_inner())
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(response))
    }
}
