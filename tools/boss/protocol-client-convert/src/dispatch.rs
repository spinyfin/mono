//! Dispatch, focus, condition, stuck-report, selected-product, setting, and
//! CI-job conversions shared by the operator handlers and bossctl.

use std::collections::BTreeMap;

use boss_protocol::rpc::replies::{AutomationStateResult, DispatchConcurrencyResult, DispatchStateResult, SettingSet};
use boss_protocol::{
    CiJobFailureClassification, CiJobLogExcerpt, CiJobRetryReceipt, CiJobTargetDetail, CiRetryTarget, ConditionKind,
    ConditionScope, CoordinatorConfigStatus, CoordinatorsConfigSnapshot, DispatchFocusAction, DispatchFocusState,
    DispatchFocusTarget, DispatchFocusTargetKind, DispatchPauseScope, EngineCondition, EngineHealthIssue,
    FailureStreakPhase, FleetConditionEvidence, ProgressionCalibration, ProgressionLimit, SelectedProductState,
    SpawnFailureStreak, StuckBucket, StuckReport, StuckRow,
};
use boss_protocol_client_operator::v1 as proto;

use crate::{ConvertError, u64_to_usize};

proto_enum!(
    dispatch_pause_scope_to_proto,
    dispatch_pause_scope_from_proto,
    DispatchPauseScope,
    DispatchPauseScope,
    [NewWork, AllSpawns]
);
proto_enum!(
    dispatch_focus_action_to_proto,
    dispatch_focus_action_from_proto,
    DispatchFocusAction,
    DispatchFocusAction,
    [Set, Add, Remove, Clear]
);
proto_enum!(
    dispatch_focus_target_kind_to_proto,
    dispatch_focus_target_kind_from_proto,
    DispatchFocusTargetKind,
    DispatchFocusTargetKind,
    [Project, Product]
);
proto_enum!(
    failure_streak_phase_to_proto,
    failure_streak_phase_from_proto,
    FailureStreakPhase,
    FailureStreakPhase,
    [PreStart, PostStart]
);
proto_enum!(
    condition_kind_to_proto,
    condition_kind_from_proto,
    ConditionKind,
    ConditionKind,
    [
        DriverCliAdmissionRefused,
        DriverQuotaExhausted,
        DriverQuotaNearLimit,
        DriverCreditState,
        DriverQuotaProbeFailure,
        DriverCredentialFailure,
        DriverSpawnFailureStreak,
        DriverRunFailureStreak,
        DriverRateLimited,
        CiInfrastructureFailure,
        CiStalled,
        InfrastructureUnreachable,
        MergeDetectionStalled,
        HostDiskHeadroom,
        KiroConcurrencyLimited,
        DriverThrottlingStorm,
        BedrockBudgetNearLimit,
        BedrockBudgetHeld,
        OpenRouterBudgetNearLimit,
        OpenRouterBudgetHeld,
        GithubTrafficPaused,
    ]
);
proto_enum!(
    stuck_bucket_to_proto,
    stuck_bucket_from_proto,
    StuckBucket,
    StuckBucket,
    [
        Parked,
        WaitingOnHuman,
        WaitingOnCapacity,
        WaitingOnDependency,
        ParkedUpstream,
        ProgressionInFlight,
        ProgressionFailing,
        EngineStuck,
    ]
);
proto_enum!(
    ci_retry_target_to_proto,
    ci_retry_target_from_proto,
    CiRetryTarget,
    CiRetryTarget,
    [Job, Build]
);

pub fn optional_dispatch_pause_scope_to_proto(scope: Option<DispatchPauseScope>) -> Option<i32> {
    scope.map(|scope| dispatch_pause_scope_to_proto(scope) as i32)
}

pub fn optional_dispatch_pause_scope_from_proto(
    scope: Option<i32>,
) -> Result<Option<DispatchPauseScope>, ConvertError> {
    scope.map(dispatch_pause_scope_from_proto).transpose()
}

pub fn dispatch_state_to_proto(reply: &DispatchStateResult) -> proto::DispatchPauseState {
    proto::DispatchPauseState {
        paused: reply.paused,
        paused_since_epoch_s: reply.paused_since_epoch_s,
        reviews_exempt: reply.reviews_exempt,
        reason: reply.reason.clone(),
        scope: optional_dispatch_pause_scope_to_proto(reply.scope),
        origin: reply.origin.clone(),
    }
}

pub fn dispatch_state_from_proto(msg: proto::DispatchPauseState) -> Result<DispatchStateResult, ConvertError> {
    Ok(DispatchStateResult {
        paused: msg.paused,
        paused_since_epoch_s: msg.paused_since_epoch_s,
        reviews_exempt: msg.reviews_exempt,
        reason: msg.reason,
        scope: optional_dispatch_pause_scope_from_proto(msg.scope)?,
        origin: msg.origin,
    })
}

pub fn automation_state_to_proto(reply: &AutomationStateResult) -> proto::AutomationPauseState {
    proto::AutomationPauseState {
        paused: reply.paused,
        paused_since_epoch_s: reply.paused_since_epoch_s,
        reason: reply.reason.clone(),
    }
}

pub fn automation_state_from_proto(msg: proto::AutomationPauseState) -> AutomationStateResult {
    AutomationStateResult {
        paused: msg.paused,
        paused_since_epoch_s: msg.paused_since_epoch_s,
        reason: msg.reason,
    }
}

pub fn dispatch_focus_target_to_proto(target: &DispatchFocusTarget) -> proto::DispatchFocusTarget {
    proto::DispatchFocusTarget {
        kind: dispatch_focus_target_kind_to_proto(target.kind) as i32,
        id: target.id.clone(),
        short_id: target.short_id,
        name: target.name.clone(),
    }
}

pub fn dispatch_focus_target_from_proto(
    target: proto::DispatchFocusTarget,
) -> Result<DispatchFocusTarget, ConvertError> {
    Ok(DispatchFocusTarget {
        kind: dispatch_focus_target_kind_from_proto(target.kind)?,
        id: target.id,
        short_id: target.short_id,
        name: target.name,
    })
}

pub fn dispatch_focus_state_to_proto(focus: &DispatchFocusState) -> proto::DispatchFocusState {
    proto::DispatchFocusState {
        active: focus.active,
        targets: focus.targets.iter().map(dispatch_focus_target_to_proto).collect(),
        held_count: focus.held_count as u64,
        restore_error: focus.restore_error.clone(),
    }
}

pub fn dispatch_focus_state_from_proto(focus: proto::DispatchFocusState) -> Result<DispatchFocusState, ConvertError> {
    Ok(DispatchFocusState {
        active: focus.active,
        targets: focus
            .targets
            .into_iter()
            .map(dispatch_focus_target_from_proto)
            .collect::<Result<_, _>>()?,
        held_count: u64_to_usize("held_count", focus.held_count)?,
        restore_error: focus.restore_error,
    })
}

pub fn engine_health_issue_to_proto(issue: &EngineHealthIssue) -> proto::EngineHealthIssue {
    proto::EngineHealthIssue {
        kind: issue.kind.clone(),
        severity: issue.severity.clone(),
        title: issue.title.clone(),
        body: issue.body.clone(),
    }
}

pub fn engine_health_issue_from_proto(issue: proto::EngineHealthIssue) -> EngineHealthIssue {
    EngineHealthIssue {
        kind: issue.kind,
        severity: issue.severity,
        title: issue.title,
        body: issue.body,
    }
}

pub fn spawn_failure_streak_to_proto(streak: &SpawnFailureStreak) -> proto::SpawnFailureStreak {
    proto::SpawnFailureStreak {
        driver: streak.driver.clone(),
        worker_kind: streak.worker_kind.clone(),
        consecutive_failures: streak.consecutive_failures,
        first_failure_epoch_s: streak.first_failure_epoch_s,
        latest_failure_epoch_s: streak.latest_failure_epoch_s,
        latest_error: streak.latest_error.clone(),
        latest_execution_id: streak.latest_execution_id.clone(),
        counted_runs: streak.counted_runs.clone(),
        phase: failure_streak_phase_to_proto(streak.phase) as i32,
        distinct_work_items: streak.distinct_work_items,
    }
}

pub fn spawn_failure_streak_from_proto(streak: proto::SpawnFailureStreak) -> Result<SpawnFailureStreak, ConvertError> {
    Ok(SpawnFailureStreak::builder()
        .driver(streak.driver)
        .worker_kind(streak.worker_kind)
        .consecutive_failures(streak.consecutive_failures)
        .first_failure_epoch_s(streak.first_failure_epoch_s)
        .latest_failure_epoch_s(streak.latest_failure_epoch_s)
        .latest_error(streak.latest_error)
        .latest_execution_id(streak.latest_execution_id)
        .counted_runs(streak.counted_runs)
        .phase(failure_streak_phase_from_proto(streak.phase)?)
        .maybe_distinct_work_items(streak.distinct_work_items)
        .build())
}

pub fn condition_scope_to_proto(scope: &ConditionScope) -> proto::ConditionScope {
    use proto::condition_scope::Kind;
    let kind = match scope {
        ConditionScope::Driver(target) => Kind::Driver(target.clone()),
        ConditionScope::Host(target) => Kind::Host(target.clone()),
        ConditionScope::Repo(target) => Kind::Repo(target.clone()),
        ConditionScope::Queue(target) => Kind::Queue(target.clone()),
    };
    proto::ConditionScope { kind: Some(kind) }
}

pub fn condition_scope_from_proto(scope: proto::ConditionScope) -> Result<ConditionScope, ConvertError> {
    use proto::condition_scope::Kind;
    Ok(
        match scope.kind.ok_or(ConvertError::MissingField("condition.scope.kind"))? {
            Kind::Driver(target) => ConditionScope::Driver(target),
            Kind::Host(target) => ConditionScope::Host(target),
            Kind::Repo(target) => ConditionScope::Repo(target),
            Kind::Queue(target) => ConditionScope::Queue(target),
        },
    )
}

pub fn fleet_evidence_to_proto(evidence: &FleetConditionEvidence) -> proto::FleetConditionEvidence {
    use proto::fleet_condition_evidence::Kind;
    let kind = match evidence {
        FleetConditionEvidence::InfrastructureUnreachable {
            host_id,
            endpoint,
            waiting_items,
        } => Kind::InfrastructureUnreachable(proto::InfrastructureUnreachableEvidence {
            host_id: host_id.clone(),
            endpoint: endpoint.clone(),
            waiting_items: *waiting_items as u64,
        }),
        FleetConditionEvidence::CiStalled {
            waiting_pr_urls,
            auto_retried_prs,
        } => Kind::CiStalled(proto::CiStalledEvidence {
            waiting_pr_urls: waiting_pr_urls.clone(),
            auto_retried_prs: *auto_retried_prs as u64,
        }),
        FleetConditionEvidence::MergeDetectionStalled {
            consecutive_abandoned,
            unfinished_items,
        } => Kind::MergeDetectionStalled(proto::MergeDetectionStalledEvidence {
            consecutive_abandoned: *consecutive_abandoned,
            unfinished_items: *unfinished_items as u64,
        }),
    };
    proto::FleetConditionEvidence { kind: Some(kind) }
}

pub fn fleet_evidence_from_proto(
    evidence: proto::FleetConditionEvidence,
) -> Result<FleetConditionEvidence, ConvertError> {
    use proto::fleet_condition_evidence::Kind;
    Ok(
        match evidence.kind.ok_or(ConvertError::MissingField("fleet_evidence.kind"))? {
            Kind::InfrastructureUnreachable(value) => FleetConditionEvidence::InfrastructureUnreachable {
                host_id: value.host_id,
                endpoint: value.endpoint,
                waiting_items: u64_to_usize("fleet_evidence.waiting_items", value.waiting_items)?,
            },
            Kind::CiStalled(value) => FleetConditionEvidence::CiStalled {
                waiting_pr_urls: value.waiting_pr_urls,
                auto_retried_prs: u64_to_usize("fleet_evidence.auto_retried_prs", value.auto_retried_prs)?,
            },
            Kind::MergeDetectionStalled(value) => FleetConditionEvidence::MergeDetectionStalled {
                consecutive_abandoned: value.consecutive_abandoned,
                unfinished_items: u64_to_usize("fleet_evidence.unfinished_items", value.unfinished_items)?,
            },
        },
    )
}

pub fn engine_condition_to_proto(condition: &EngineCondition) -> proto::EngineCondition {
    proto::EngineCondition {
        kind: condition_kind_to_proto(condition.kind) as i32,
        scope: Some(condition_scope_to_proto(&condition.scope)),
        since_epoch_s: condition.since_epoch_s,
        last_seen_epoch_s: condition.last_seen_epoch_s,
        evidence: condition.evidence.clone(),
        recommended_handling: condition.recommended_handling.clone(),
        fleet_evidence: condition.fleet_evidence.as_ref().map(fleet_evidence_to_proto),
    }
}

pub fn engine_condition_from_proto(condition: proto::EngineCondition) -> Result<EngineCondition, ConvertError> {
    Ok(EngineCondition::builder()
        .kind(condition_kind_from_proto(condition.kind)?)
        .scope(condition_scope_from_proto(
            condition.scope.ok_or(ConvertError::MissingField("condition.scope"))?,
        )?)
        .since_epoch_s(condition.since_epoch_s)
        .last_seen_epoch_s(condition.last_seen_epoch_s)
        .evidence(condition.evidence)
        .recommended_handling(condition.recommended_handling)
        .maybe_fleet_evidence(condition.fleet_evidence.map(fleet_evidence_from_proto).transpose()?)
        .build())
}

pub fn coordinator_status_to_proto(status: &CoordinatorConfigStatus) -> proto::CoordinatorConfigStatus {
    proto::CoordinatorConfigStatus {
        driver: status.driver.clone(),
        configured_driver: status.configured_driver.clone(),
        model: status.model.clone(),
        effort: status.effort.clone(),
        configured_model: status.configured_model.clone(),
        env_override_var: status.env_override_var.clone(),
        env_override_value: status.env_override_value.clone(),
        running: status.running,
        running_driver: status.running_driver.clone(),
        running_model: status.running_model.clone(),
        running_effort: status.running_effort.clone(),
        restart_pending: status.restart_pending,
        busy: status.busy,
        enabled: status.enabled,
        native_chat_enabled: status.native_chat_enabled,
    }
}

pub fn coordinator_status_from_proto(status: proto::CoordinatorConfigStatus) -> CoordinatorConfigStatus {
    CoordinatorConfigStatus::builder()
        .driver(status.driver)
        .configured_driver(status.configured_driver)
        .model(status.model)
        .effort(status.effort)
        .configured_model(status.configured_model)
        .maybe_env_override_var(status.env_override_var)
        .maybe_env_override_value(status.env_override_value)
        .running(status.running)
        .maybe_running_driver(status.running_driver)
        .maybe_running_model(status.running_model)
        .maybe_running_effort(status.running_effort)
        .restart_pending(status.restart_pending)
        .busy(status.busy)
        .enabled(status.enabled)
        .native_chat_enabled(status.native_chat_enabled)
        .build()
}

pub fn coordinators_to_proto(snapshot: &CoordinatorsConfigSnapshot) -> proto::CoordinatorsConfigSnapshot {
    proto::CoordinatorsConfigSnapshot {
        interactive: Some(coordinator_status_to_proto(&snapshot.interactive)),
        background: Some(coordinator_status_to_proto(&snapshot.background)),
    }
}

pub fn coordinators_from_proto(
    snapshot: proto::CoordinatorsConfigSnapshot,
) -> Result<CoordinatorsConfigSnapshot, ConvertError> {
    Ok(CoordinatorsConfigSnapshot {
        interactive: coordinator_status_from_proto(
            snapshot
                .interactive
                .ok_or(ConvertError::MissingField("coordinators.interactive"))?,
        ),
        background: coordinator_status_from_proto(
            snapshot
                .background
                .ok_or(ConvertError::MissingField("coordinators.background"))?,
        ),
    })
}

/// Composed `GetDispatchState` payload: the five `bossctl state` older reads.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct DispatchSnapshot {
    pub dispatch: DispatchStateResult,
    pub automation: AutomationStateResult,
    pub spawn_failure_streaks: Vec<SpawnFailureStreak>,
    pub issues: Vec<EngineHealthIssue>,
    pub focus: Option<DispatchFocusState>,
    pub focus_error: Option<String>,
    pub coordinators: Option<CoordinatorsConfigSnapshot>,
    pub coordinators_error: Option<String>,
}

pub fn dispatch_snapshot_to_proto(snapshot: &DispatchSnapshot) -> proto::GetDispatchStateResponse {
    proto::GetDispatchStateResponse {
        dispatch: Some(dispatch_state_to_proto(&snapshot.dispatch)),
        automation: Some(automation_state_to_proto(&snapshot.automation)),
        spawn_failure_streaks: snapshot
            .spawn_failure_streaks
            .iter()
            .map(spawn_failure_streak_to_proto)
            .collect(),
        issues: snapshot.issues.iter().map(engine_health_issue_to_proto).collect(),
        focus: snapshot.focus.as_ref().map(dispatch_focus_state_to_proto),
        focus_error: snapshot.focus_error.clone(),
        coordinators: snapshot.coordinators.as_ref().map(coordinators_to_proto),
        coordinators_error: snapshot.coordinators_error.clone(),
    }
}

pub fn dispatch_snapshot_from_proto(
    response: proto::GetDispatchStateResponse,
) -> Result<DispatchSnapshot, ConvertError> {
    Ok(DispatchSnapshot {
        dispatch: dispatch_state_from_proto(response.dispatch.ok_or(ConvertError::MissingField("dispatch"))?)?,
        automation: automation_state_from_proto(response.automation.ok_or(ConvertError::MissingField("automation"))?),
        spawn_failure_streaks: response
            .spawn_failure_streaks
            .into_iter()
            .map(spawn_failure_streak_from_proto)
            .collect::<Result<_, _>>()?,
        issues: response
            .issues
            .into_iter()
            .map(engine_health_issue_from_proto)
            .collect(),
        focus: response.focus.map(dispatch_focus_state_from_proto).transpose()?,
        focus_error: response.focus_error,
        coordinators: response.coordinators.map(coordinators_from_proto).transpose()?,
        coordinators_error: response.coordinators_error,
    })
}

pub fn dispatch_concurrency_to_proto(reply: &DispatchConcurrencyResult) -> proto::SetDispatchConcurrencyResponse {
    proto::SetDispatchConcurrencyResponse {
        limit: reply.limit as u64,
        max: reply.max as u64,
        clamped_from: reply.clamped_from.map(|value| value as u64),
    }
}

pub fn dispatch_concurrency_from_proto(
    reply: proto::SetDispatchConcurrencyResponse,
) -> Result<DispatchConcurrencyResult, ConvertError> {
    Ok(DispatchConcurrencyResult {
        limit: u64_to_usize("limit", reply.limit)?,
        max: u64_to_usize("max", reply.max)?,
        clamped_from: reply
            .clamped_from
            .map(|value| u64_to_usize("clamped_from", value))
            .transpose()?,
    })
}

fn progression_limit_to_proto(limit: &ProgressionLimit) -> proto::ProgressionLimit {
    proto::ProgressionLimit {
        value: limit.value,
        source: limit.source.clone(),
        basis: limit.basis.clone(),
    }
}

fn progression_limit_from_proto(limit: proto::ProgressionLimit) -> ProgressionLimit {
    ProgressionLimit {
        value: limit.value,
        source: limit.source,
        basis: limit.basis,
    }
}

fn map_u64_from_proto(map: std::collections::HashMap<String, u64>) -> BTreeMap<String, u64> {
    map.into_iter().collect()
}

pub fn stuck_row_to_proto(row: &StuckRow) -> proto::StuckRow {
    proto::StuckRow {
        work_item_id: row.work_item_id.clone(),
        age_in_state_secs: row.age_in_state_secs,
        bucket: stuck_bucket_to_proto(row.bucket.clone()) as i32,
        classification: row.classification.clone(),
        last_ledger_basis: row.last_ledger_basis.clone(),
        name: row.name.clone(),
        age_is_lower_bound: row.age_is_lower_bound,
        failure_basis: row.failure_basis.clone(),
        wait_reason: row.wait_reason.clone(),
        wait_label: row.wait_label.clone(),
        progression_note: row.progression_note.clone(),
        entered_state_at_epoch_s: row.entered_state_at_epoch_s,
    }
}

pub fn stuck_row_from_proto(row: proto::StuckRow) -> Result<StuckRow, ConvertError> {
    Ok(StuckRow::builder()
        .work_item_id(row.work_item_id)
        .age_in_state_secs(row.age_in_state_secs)
        .bucket(stuck_bucket_from_proto(row.bucket)?)
        .classification(row.classification)
        .last_ledger_basis(row.last_ledger_basis)
        .name(row.name)
        .age_is_lower_bound(row.age_is_lower_bound)
        .maybe_failure_basis(row.failure_basis)
        .maybe_wait_reason(row.wait_reason)
        .maybe_wait_label(row.wait_label)
        .maybe_progression_note(row.progression_note)
        .maybe_entered_state_at_epoch_s(row.entered_state_at_epoch_s)
        .build())
}

pub fn stuck_report_to_proto(report: &StuckReport) -> proto::StuckReport {
    proto::StuckReport {
        progression_calibration: report
            .progression_calibration
            .as_ref()
            .map(|cal| proto::ProgressionCalibration {
                computed_at: cal.computed_at,
                window_start: cal.window_start,
                snapshot_days: cal.snapshot_days as u64,
                minimum_snapshot_days: cal.minimum_snapshot_days as u64,
                inputs: cal.inputs.clone().into_iter().collect(),
                limits: cal
                    .limits
                    .iter()
                    .map(|(key, limit)| (key.clone(), progression_limit_to_proto(limit)))
                    .collect(),
                fingerprint_changes_per_item: cal.fingerprint_changes_per_item.clone().into_iter().collect(),
                fingerprint_risk: cal.fingerprint_risk.clone(),
            }),
        generated_at_epoch_s: report.generated_at_epoch_s,
        minimum_age_secs: report.minimum_age_secs,
        since_epoch_s: report.since_epoch_s,
        question_since_epoch_s: report.question_since_epoch_s,
        rows: report.rows.iter().map(stuck_row_to_proto).collect(),
        questions_filed: report.questions_filed,
        questions_filed_by_stuck_kind: report.questions_filed_by_stuck_kind.clone().into_iter().collect(),
        unconverted_declared_blockers: report.unconverted_declared_blockers,
    }
}

pub fn stuck_report_from_proto(report: proto::StuckReport) -> Result<StuckReport, ConvertError> {
    Ok(StuckReport::builder()
        .maybe_progression_calibration(
            report
                .progression_calibration
                .map(|cal| {
                    Ok(ProgressionCalibration::builder()
                        .computed_at(cal.computed_at)
                        .window_start(cal.window_start)
                        .snapshot_days(u64_to_usize("snapshot_days", cal.snapshot_days)?)
                        .minimum_snapshot_days(u64_to_usize("minimum_snapshot_days", cal.minimum_snapshot_days)?)
                        .inputs(map_u64_from_proto(cal.inputs))
                        .limits(
                            cal.limits
                                .into_iter()
                                .map(|(key, limit)| (key, progression_limit_from_proto(limit)))
                                .collect(),
                        )
                        .fingerprint_changes_per_item(map_u64_from_proto(cal.fingerprint_changes_per_item))
                        .fingerprint_risk(cal.fingerprint_risk)
                        .build())
                })
                .transpose()?,
        )
        .generated_at_epoch_s(report.generated_at_epoch_s)
        .minimum_age_secs(report.minimum_age_secs)
        .maybe_since_epoch_s(report.since_epoch_s)
        .maybe_question_since_epoch_s(report.question_since_epoch_s)
        .rows(
            report
                .rows
                .into_iter()
                .map(stuck_row_from_proto)
                .collect::<Result<_, _>>()?,
        )
        .questions_filed(report.questions_filed)
        .questions_filed_by_stuck_kind(map_u64_from_proto(report.questions_filed_by_stuck_kind))
        .unconverted_declared_blockers(report.unconverted_declared_blockers)
        .build())
}

pub fn selected_product_to_proto(state: &SelectedProductState) -> proto::SelectedProductState {
    use proto::selected_product_state::Status;
    let status = match state {
        SelectedProductState::Selected {
            product_id,
            name,
            slug,
            reported_at,
        } => Status::Selected(proto::SelectedProductSelected {
            product_id: product_id.clone(),
            name: name.clone(),
            slug: slug.clone(),
            reported_at: reported_at.clone(),
        }),
        SelectedProductState::AppNotConnected => Status::AppNotConnected(proto::SelectedProductAppNotConnected {}),
        SelectedProductState::NoSelection => Status::NoSelection(proto::SelectedProductNoSelection {}),
        SelectedProductState::ProductUnknown { product_id } => Status::ProductUnknown(proto::SelectedProductUnknown {
            product_id: product_id.clone(),
        }),
    };
    proto::SelectedProductState { status: Some(status) }
}

pub fn selected_product_from_proto(state: proto::SelectedProductState) -> Result<SelectedProductState, ConvertError> {
    use proto::selected_product_state::Status;
    Ok(
        match state
            .status
            .ok_or(ConvertError::MissingField("selected_product.status"))?
        {
            Status::Selected(selected) => SelectedProductState::Selected {
                product_id: selected.product_id,
                name: selected.name,
                slug: selected.slug,
                reported_at: selected.reported_at,
            },
            Status::AppNotConnected(_) => SelectedProductState::AppNotConnected,
            Status::NoSelection(_) => SelectedProductState::NoSelection,
            Status::ProductUnknown(unknown) => SelectedProductState::ProductUnknown {
                product_id: unknown.product_id,
            },
        },
    )
}

pub fn setting_set_to_proto(reply: &SettingSet) -> proto::SetSettingResponse {
    proto::SetSettingResponse {
        key: reply.key.clone(),
        enabled: reply.enabled,
        value: reply.value.clone(),
        int_value: reply.int_value,
        coordinators: reply.coordinators.as_ref().map(coordinators_to_proto),
    }
}

pub fn setting_set_from_proto(reply: proto::SetSettingResponse) -> Result<SettingSet, ConvertError> {
    Ok(SettingSet {
        key: reply.key,
        enabled: reply.enabled,
        value: reply.value,
        int_value: reply.int_value,
        coordinators: reply.coordinators.map(coordinators_from_proto).transpose()?,
    })
}

pub fn ci_job_target_to_proto(target: &CiJobTargetDetail) -> proto::CiJobTargetDetail {
    proto::CiJobTargetDetail {
        label: target.label.clone(),
        status: target.status.clone(),
        error: target.error.clone(),
    }
}

pub fn ci_job_target_from_proto(target: proto::CiJobTargetDetail) -> CiJobTargetDetail {
    CiJobTargetDetail {
        label: target.label,
        status: target.status,
        error: target.error,
    }
}

pub fn ci_classification_to_proto(cls: &CiJobFailureClassification) -> proto::CiJobFailureClassification {
    proto::CiJobFailureClassification {
        verdict: cls.verdict.clone(),
        source: cls.source.clone(),
        evidence: cls.evidence.clone(),
        matched_signature: cls.matched_signature.clone(),
        signal_label: cls.signal_label.clone(),
    }
}

pub fn ci_classification_from_proto(cls: proto::CiJobFailureClassification) -> CiJobFailureClassification {
    CiJobFailureClassification::builder()
        .verdict(cls.verdict)
        .source(cls.source)
        .maybe_evidence(cls.evidence)
        .maybe_matched_signature(cls.matched_signature)
        .maybe_signal_label(cls.signal_label)
        .build()
}

pub fn ci_job_log_to_proto(log: &CiJobLogExcerpt) -> proto::CiJobLogExcerpt {
    proto::CiJobLogExcerpt {
        available_jobs: log.available_jobs.clone(),
        classification: Some(ci_classification_to_proto(&log.classification)),
        conclusion: log.conclusion.clone(),
        job_name: log.job_name.clone(),
        pr_url: log.pr_url.clone(),
        provider: log.provider.clone(),
        targets: log.targets.iter().map(ci_job_target_to_proto).collect(),
        url: log.url.clone(),
        agent: log.agent.clone(),
        build_id: log.build_id.clone(),
        head_sha: log.head_sha.clone(),
        job_id: log.job_id.clone(),
        log_tail: log.log_tail.clone(),
        os: log.os.clone(),
    }
}

pub fn ci_job_log_from_proto(log: proto::CiJobLogExcerpt) -> Result<CiJobLogExcerpt, ConvertError> {
    Ok(CiJobLogExcerpt::builder()
        .available_jobs(log.available_jobs)
        .classification(ci_classification_from_proto(
            log.classification
                .ok_or(ConvertError::MissingField("ci_job_log.classification"))?,
        ))
        .conclusion(log.conclusion)
        .job_name(log.job_name)
        .pr_url(log.pr_url)
        .provider(log.provider)
        .targets(log.targets.into_iter().map(ci_job_target_from_proto).collect())
        .url(log.url)
        .maybe_agent(log.agent)
        .maybe_build_id(log.build_id)
        .maybe_head_sha(log.head_sha)
        .maybe_job_id(log.job_id)
        .maybe_log_tail(log.log_tail)
        .maybe_os(log.os)
        .build())
}

pub fn ci_retry_receipt_to_proto(receipt: &CiJobRetryReceipt) -> proto::CiJobRetryReceipt {
    proto::CiJobRetryReceipt {
        classification_verdict: receipt.classification_verdict.clone(),
        evidence: receipt.evidence.clone(),
        job_id: receipt.job_id.clone(),
        job_name: receipt.job_name.clone(),
        pr_url: receipt.pr_url.clone(),
        provider_output: receipt.provider_output.clone(),
        reason: receipt.reason.clone(),
        build_id: receipt.build_id.clone(),
        gatekeeper_action_id: receipt.gatekeeper_action_id.clone(),
        head_sha: receipt.head_sha.clone(),
        matched_signature: receipt.matched_signature.clone(),
        retry_job_id: receipt.retry_job_id.clone(),
        signal_label: receipt.signal_label.clone(),
        retry_target: ci_retry_target_to_proto(receipt.retry_target) as i32,
    }
}

pub fn ci_retry_receipt_from_proto(receipt: proto::CiJobRetryReceipt) -> Result<CiJobRetryReceipt, ConvertError> {
    Ok(CiJobRetryReceipt::builder()
        .classification_verdict(receipt.classification_verdict)
        .evidence(receipt.evidence)
        .job_id(receipt.job_id)
        .job_name(receipt.job_name)
        .pr_url(receipt.pr_url)
        .provider_output(receipt.provider_output)
        .reason(receipt.reason)
        .maybe_build_id(receipt.build_id)
        .maybe_gatekeeper_action_id(receipt.gatekeeper_action_id)
        .maybe_head_sha(receipt.head_sha)
        .maybe_matched_signature(receipt.matched_signature)
        .maybe_retry_job_id(receipt.retry_job_id)
        .maybe_signal_label(receipt.signal_label)
        .retry_target(ci_retry_target_from_proto(receipt.retry_target)?)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_enum_round_trips;

    fn sample_focus() -> DispatchFocusState {
        DispatchFocusState {
            active: true,
            targets: vec![
                DispatchFocusTarget {
                    kind: DispatchFocusTargetKind::Project,
                    id: "proj_1".into(),
                    short_id: Some(12),
                    name: "Focus".into(),
                },
                DispatchFocusTarget {
                    kind: DispatchFocusTargetKind::Product,
                    id: "prod_1".into(),
                    short_id: None,
                    name: "boss".into(),
                },
            ],
            held_count: 7,
            restore_error: Some("db locked".into()),
        }
    }

    fn sample_coordinator() -> CoordinatorConfigStatus {
        CoordinatorConfigStatus::builder()
            .driver("claude")
            .configured_driver("claude")
            .model("opus")
            .effort("high")
            .configured_model("opus")
            .env_override_var("BOSS_COORDINATOR_MODEL")
            .env_override_value("sonnet")
            .running(true)
            .running_driver("claude")
            .running_model("opus")
            .running_effort("high")
            .restart_pending(true)
            .busy(true)
            .enabled(true)
            .native_chat_enabled(true)
            .build()
    }

    fn sample_snapshot() -> DispatchSnapshot {
        DispatchSnapshot {
            dispatch: DispatchStateResult {
                paused: true,
                paused_since_epoch_s: Some(1_700_000_000),
                reviews_exempt: false,
                reason: Some("spawn path".into()),
                scope: Some(DispatchPauseScope::AllSpawns),
                origin: Some("operator".into()),
            },
            automation: AutomationStateResult {
                paused: true,
                paused_since_epoch_s: Some(1_700_000_100),
                reason: Some("too many tasks".into()),
            },
            spawn_failure_streaks: vec![
                SpawnFailureStreak::builder()
                    .driver("codex")
                    .worker_kind("standard")
                    .consecutive_failures(3)
                    .first_failure_epoch_s(10)
                    .latest_failure_epoch_s(30)
                    .latest_error("spawn failed")
                    .latest_execution_id("exec_1")
                    .counted_runs(vec!["exec_0".into(), "exec_1".into()])
                    .phase(FailureStreakPhase::PostStart)
                    .distinct_work_items(2)
                    .build(),
            ],
            issues: vec![EngineHealthIssue {
                kind: "driver_quota_exhausted".into(),
                severity: "error".into(),
                title: "Quota exhausted".into(),
                body: "Wait for reset".into(),
            }],
            focus: Some(sample_focus()),
            focus_error: None,
            coordinators: Some(CoordinatorsConfigSnapshot {
                interactive: sample_coordinator(),
                background: sample_coordinator(),
            }),
            coordinators_error: None,
        }
    }

    #[test]
    fn dispatch_snapshot_round_trips_and_rejects_missing_required() {
        let original = sample_snapshot();
        let proto = dispatch_snapshot_to_proto(&original);
        assert_eq!(
            dispatch_snapshot_to_proto(&dispatch_snapshot_from_proto(proto.clone()).unwrap()),
            proto
        );
        let mut missing = proto;
        missing.dispatch = None;
        assert!(matches!(
            dispatch_snapshot_from_proto(missing),
            Err(ConvertError::MissingField("dispatch"))
        ));
        let mut original = sample_snapshot();
        original.focus = None;
        original.focus_error = Some("old engine".into());
        original.coordinators = None;
        original.coordinators_error = Some("unavailable".into());
        original.dispatch.paused = false;
        original.dispatch.scope = None;
        original.dispatch.origin = None;
        original.dispatch.reason = None;
        original.dispatch.paused_since_epoch_s = None;
        let proto = dispatch_snapshot_to_proto(&original);
        assert_eq!(
            dispatch_snapshot_to_proto(&dispatch_snapshot_from_proto(proto.clone()).unwrap()),
            proto
        );
    }

    #[test]
    fn conditions_and_fleet_evidence_round_trip() {
        for scope in [
            ConditionScope::Driver("bedrock".into()),
            ConditionScope::Host("rascal".into()),
            ConditionScope::Repo("spinyfin/mono".into()),
            ConditionScope::Queue("ci".into()),
        ] {
            assert_eq!(
                condition_scope_from_proto(condition_scope_to_proto(&scope)).unwrap(),
                scope
            );
        }
        let condition = EngineCondition::builder()
            .kind(ConditionKind::InfrastructureUnreachable)
            .scope(ConditionScope::Host("rascal".into()))
            .since_epoch_s(1)
            .last_seen_epoch_s(2)
            .evidence("ssh refused")
            .recommended_handling("Check the host")
            .fleet_evidence(FleetConditionEvidence::InfrastructureUnreachable {
                host_id: "rascal".into(),
                endpoint: "rascal:22".into(),
                waiting_items: 4,
            })
            .build();
        assert_eq!(
            engine_condition_from_proto(engine_condition_to_proto(&condition)).unwrap(),
            condition
        );
        let stalled = EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(1)
            .last_seen_epoch_s(2)
            .evidence("stalled")
            .recommended_handling("wait")
            .fleet_evidence(FleetConditionEvidence::CiStalled {
                waiting_pr_urls: vec!["https://github.com/spinyfin/mono/pull/1".into()],
                auto_retried_prs: 2,
            })
            .build();
        assert_eq!(
            engine_condition_from_proto(engine_condition_to_proto(&stalled)).unwrap(),
            stalled
        );
        assert_eq!(
            condition_scope_from_proto(proto::ConditionScope::default()),
            Err(ConvertError::MissingField("condition.scope.kind"))
        );
    }

    #[test]
    fn stuck_report_and_selected_product_round_trip() {
        let mut limits = BTreeMap::new();
        limits.insert(
            "daily".into(),
            ProgressionLimit {
                value: Some(3),
                source: "calibration".into(),
                basis: "7d".into(),
            },
        );
        let mut inputs = BTreeMap::new();
        inputs.insert("stuck".into(), 9);
        let mut fingerprints = BTreeMap::new();
        fingerprints.insert("task_1".into(), 0);
        let mut by_kind = BTreeMap::new();
        by_kind.insert("waiting_on_human".into(), 2);
        let report = StuckReport::builder()
            .progression_calibration(
                ProgressionCalibration::builder()
                    .computed_at(10)
                    .window_start(1)
                    .snapshot_days(7)
                    .minimum_snapshot_days(3)
                    .inputs(inputs)
                    .limits(limits)
                    .fingerprint_changes_per_item(fingerprints)
                    .fingerprint_risk("low")
                    .build(),
            )
            .generated_at_epoch_s(20)
            .minimum_age_secs(3600)
            .since_epoch_s(5)
            .question_since_epoch_s(5)
            .rows(vec![
                StuckRow::builder()
                    .work_item_id("task_1")
                    .age_in_state_secs(4000)
                    .bucket(StuckBucket::WaitingOnHuman)
                    .classification("blocked")
                    .last_ledger_basis("status")
                    .name("Stuck")
                    .age_is_lower_bound(true)
                    .failure_basis("question")
                    .wait_reason("waiting_on_human")
                    .wait_label("Waiting on a human")
                    .progression_note("leave it")
                    .entered_state_at_epoch_s(8)
                    .build(),
            ])
            .questions_filed(2)
            .questions_filed_by_stuck_kind(by_kind)
            .unconverted_declared_blockers(1)
            .build();
        assert_eq!(
            serde_json::to_value(stuck_report_from_proto(stuck_report_to_proto(&report)).unwrap()).unwrap(),
            serde_json::to_value(&report).unwrap()
        );

        for state in [
            SelectedProductState::Selected {
                product_id: "prod_1".into(),
                name: "Boss".into(),
                slug: "boss".into(),
                reported_at: "2026-12-28T00:00:00Z".into(),
            },
            SelectedProductState::AppNotConnected,
            SelectedProductState::NoSelection,
            SelectedProductState::ProductUnknown {
                product_id: "prod_gone".into(),
            },
        ] {
            assert_eq!(
                selected_product_from_proto(selected_product_to_proto(&state)).unwrap(),
                state
            );
        }
        assert_eq!(
            selected_product_from_proto(proto::SelectedProductState::default()),
            Err(ConvertError::MissingField("selected_product.status"))
        );
    }

    #[test]
    fn setting_concurrency_and_ci_round_trip() {
        let setting = SettingSet {
            key: "client_api.listen".into(),
            enabled: false,
            value: Some("tailscale:9443".into()),
            int_value: Some(1),
            coordinators: Some(CoordinatorsConfigSnapshot {
                interactive: sample_coordinator(),
                background: sample_coordinator(),
            }),
        };
        let setting_proto = setting_set_to_proto(&setting);
        assert_eq!(
            setting_set_to_proto(&setting_set_from_proto(setting_proto.clone()).unwrap()),
            setting_proto
        );

        let concurrency = DispatchConcurrencyResult {
            limit: 8,
            max: 32,
            clamped_from: Some(64),
        };
        let concurrency_proto = dispatch_concurrency_to_proto(&concurrency);
        assert_eq!(
            dispatch_concurrency_to_proto(&dispatch_concurrency_from_proto(concurrency_proto).unwrap()),
            concurrency_proto
        );

        let log = CiJobLogExcerpt::builder()
            .available_jobs(vec!["job-a".into(), "job-b".into()])
            .classification(
                CiJobFailureClassification::builder()
                    .verdict("infra")
                    .source("live")
                    .evidence("disk full")
                    .matched_signature("disk_full")
                    .signal_label("disk full")
                    .build(),
            )
            .conclusion("FAILURE")
            .job_name("bazel-build-test")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .provider("buildkite")
            .targets(vec![CiJobTargetDetail {
                label: "//pkg:test".into(),
                status: "FAIL".into(),
                error: Some("No space left on device".into()),
            }])
            .url("https://buildkite.com/spinyfin/mono/builds/1")
            .agent("rascal")
            .build_id("500")
            .head_sha("abc")
            .job_id("job-1")
            .log_tail("error: disk")
            .os("macos")
            .build();
        assert_eq!(ci_job_log_from_proto(ci_job_log_to_proto(&log)).unwrap(), log);

        let receipt = CiJobRetryReceipt::builder()
            .classification_verdict("infra")
            .evidence("disk full")
            .job_id("job-1")
            .job_name("bazel-build-test")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .provider_output("retried")
            .reason("disk")
            .build_id("500")
            .gatekeeper_action_id("gka_1")
            .head_sha("abc")
            .matched_signature("disk_full")
            .retry_job_id("job-2")
            .signal_label("disk full")
            .retry_target(CiRetryTarget::Build)
            .build();
        assert_eq!(
            ci_retry_receipt_from_proto(ci_retry_receipt_to_proto(&receipt)).unwrap(),
            receipt
        );
        assert_eq!(
            ci_job_log_from_proto(proto::CiJobLogExcerpt::default()),
            Err(ConvertError::MissingField("ci_job_log.classification"))
        );
    }

    #[test]
    fn enums_round_trip_every_declared_value() {
        assert_enum_round_trips(dispatch_pause_scope_from_proto, dispatch_pause_scope_to_proto);
        assert_enum_round_trips(dispatch_focus_action_from_proto, dispatch_focus_action_to_proto);
        assert_enum_round_trips(
            dispatch_focus_target_kind_from_proto,
            dispatch_focus_target_kind_to_proto,
        );
        assert_enum_round_trips(failure_streak_phase_from_proto, failure_streak_phase_to_proto);
        assert_enum_round_trips(condition_kind_from_proto, condition_kind_to_proto);
        assert_enum_round_trips(stuck_bucket_from_proto, stuck_bucket_to_proto);
        assert_enum_round_trips(ci_retry_target_from_proto, ci_retry_target_to_proto);
    }
}
