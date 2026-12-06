//! Authentication and pre-dispatch confinement for unattended coordination.
use super::*;

impl ServerState {
    /// Internal supervisor registration. No RPC setter exists.
    pub fn set_bg_coordinator_pid(&self, pid: Option<libc::pid_t>) {
        *self
            .background
            .bg_coordinator_pid
            .lock()
            .expect("background pid mutex poisoned") = pid;
        *self
            .background
            .bg_coordinator_event
            .lock()
            .expect("background event mutex poisoned") = None;
    }

    pub fn current_bg_coordinator_pid(&self) -> Option<libc::pid_t> {
        *self
            .background
            .bg_coordinator_pid
            .lock()
            .expect("background pid mutex poisoned")
    }

    pub(super) fn coordinator_denial(
        &self,
        peer: &PeerClass,
        peer_pid: Option<libc::pid_t>,
        request: &FrontendRequest,
    ) -> Option<WorkerTierDenial> {
        use FrontendRequest as R;
        use boss_protocol::CoordinatorAccess;
        // If kernel identity lookup fails while an unattended session exists,
        // do not let that session fall through to the legacy human surface.
        let background = matches!(peer, PeerClass::BackgroundCoordinator)
            || (peer_pid.is_none() && self.current_bg_coordinator_pid().is_some());
        let interactive = !background
            && (matches!(peer, PeerClass::Coordinator)
                || self
                    .current_boss_pid()
                    .zip(peer_pid)
                    .is_some_and(|(root, pid)| is_descendant_of_any(pid, &[root])));
        let (reason, message) = match boss_protocol::request_contract(request).coordinator {
            CoordinatorAccess::TokenExperimentFlagOnly if background => (
                WorkerTierDenialReason::HumanOnly,
                "This action requires the human; coordinator sessions cannot authorize it.".to_owned(),
            ),
            CoordinatorAccess::TokenExperimentFlagOnly if interactive => {
                let flag_name = match request {
                    R::SetFeatureFlag { name, .. } | R::UnsetFeatureFlag { name, .. } => name.as_str(),
                    _ => unreachable!("TokenExperimentFlagOnly only applies to SetFeatureFlag/UnsetFeatureFlag"),
                };
                if !self
                    .feature_flags
                    .is_enabled(boss_feature_flags::COORDINATOR_EXPERIMENT_FLAGS_FLAG)
                {
                    (
                        WorkerTierDenialReason::HumanOnly,
                        format!(
                            "Coordinator sessions may not change feature flags while {} is switched off; this action requires the human.",
                            boss_feature_flags::COORDINATOR_EXPERIMENT_FLAGS_FLAG
                        ),
                    )
                } else if !boss_feature_flags::is_token_experiment_flag(flag_name) {
                    (
                        WorkerTierDenialReason::HumanOnly,
                        format!(
                            "Coordinator sessions may only change token-experiment flags; '{flag_name}' is not an experiment flag and requires the human."
                        ),
                    )
                } else {
                    return None;
                }
            }
            CoordinatorAccess::TokenExperimentFlagOnly => return None,
            CoordinatorAccess::Allow | CoordinatorAccess::HumanOnly => {
                if !background {
                    return None;
                }
                if matches!(request, R::ReadCiJobLog { .. } | R::RetryCiJob { .. })
                    && !self
                        .feature_flags
                        .is_enabled(boss_feature_flags::BG_COORDINATOR_CI_VERBS_FLAG)
                {
                    return Some(WorkerTierDenial {
                        verb: variant_name(request),
                        reason: WorkerTierDenialReason::HumanOnly,
                        message: "Background coordinator CI verbs are disabled (`bg_coordinator_ci_verbs` is off)."
                            .to_owned(),
                        use_instead: None,
                    });
                }
                if matches!(request, R::TriageFollowupProposal { .. })
                    && !self
                        .feature_flags
                        .is_enabled(boss_feature_flags::BG_COORDINATOR_FOLLOWUP_TRIAGE_FLAG)
                {
                    return Some(WorkerTierDenial {
                        verb: variant_name(request),
                        reason: WorkerTierDenialReason::HumanOnly,
                        message:
                            "Background coordinator follow-up triage is disabled (`bg_coordinator_followup_triage` is off)."
                                .to_owned(),
                        use_instead: None,
                    });
                }
                if background_read(request) {
                    return None;
                }
                if matches!(peer, PeerClass::BackgroundCoordinator)
                    && (matches!(request, R::ResolveGatekeeperEvent { .. })
                        || (gatekeeper::is_event_mutation(request)
                            && self
                                .background
                                .bg_coordinator_event
                                .lock()
                                .expect("background event mutex poisoned")
                                .is_some()
                            && !critical_write(request)
                            && !matches!(request, R::RequestExecution { input } if input.force || input.bypass_dispatch_pause)))
                {
                    return None;
                }
                // These human-only boundaries remain closed for background sessions.
                // Pending questions are resolved via ResolveGatekeeperEvent, never
                // AnswerOperatorQuestion.
                let reason = if critical_write(request)
                    || matches!(
                        request,
                        R::MergeWhenReady { .. }
                            | R::SetDispatchPaused { .. }
                            | R::Shutdown { .. }
                            | R::UnpopulateProject { .. }
                            | R::CreateProject { .. }
                            | R::RegisterAppSession
                            | R::RecreateCoordinator { .. }
                            | R::CoordinatorChat { .. }
                            | R::SetCoordinatorHandoff { .. }
                            | R::AnswerOperatorQuestion { .. }
                            | R::RequestExecution {
                                input: boss_protocol::RequestExecutionInput {
                                    bypass_dispatch_pause: true,
                                    ..
                                }
                            }
                            | R::RequestExecution {
                                input: boss_protocol::RequestExecutionInput { force: true, .. }
                            }
                    ) {
                    WorkerTierDenialReason::HumanOnly
                } else {
                    // Deny by default, including generic patches, bulk creation,
                    // ordinary worker control and every future RPC. No mutation is
                    // safe until an active-event transaction records its audit action.
                    WorkerTierDenialReason::BackgroundEventRequired
                };
                let message = match reason {
                    WorkerTierDenialReason::HumanOnly => {
                        "This action requires the human; coordinator sessions cannot authorize it.".to_owned()
                    }
                    _ => "Background mutations require an audited active event; this route is closed.".to_owned(),
                };
                (reason, message)
            }
        };
        Some(WorkerTierDenial {
            verb: variant_name(request),
            reason,
            message,
            use_instead: None,
        })
    }
}

/// Deliberate read allowlist, independent of replay safety or queue selection.
/// In particular, a setter being idempotent never makes it a background read.
fn background_read(request: &FrontendRequest) -> bool {
    use FrontendRequest as R;
    matches!(
        request,
        R::ListCandidates { .. }
            | R::GetGatekeeperDigest { .. }
            | R::GetGatekeeperEvent { .. }
            | R::CommentsBannerState { .. }
            | R::CommentsGet { .. }
            | R::CommentsList { .. }
            | R::FindWorkItemsByPr { .. }
            | R::GetAttentionGroup { .. }
            | R::GetAttentionItem { .. }
            | R::GetDecision { .. }
            | R::GetExecution { .. }
            | R::GetConflictRules { .. }
            | R::GetPrBody { .. }
            | R::GetPrChecks {
                wait: false,
                timeout_secs: None,
                ..
            }
            | R::GetPrDiff { .. }
            | R::GetProductDesignDoc { .. }
            | R::GetRun { .. }
            | R::GetWorkItem { .. }
            | R::GetWorkItemByShortId { .. }
            | R::GetWorkRuntimePatch { .. }
            | R::GetWorkTree { .. }
            | R::GetWorkerContext { .. }
            | R::ListAnswerAgentRuns { .. }
            | R::ListAttachments { .. }
            | R::ListAttentionGroups { .. }
            | R::ListAttentionItems { .. }
            | R::ListAttentionItemsForWorkItem { .. }
            | R::ListChores { .. }
            | R::ListDecisions { .. }
            | R::ListDeferredScopeAttentions { .. }
            | R::ListDependencies { .. }
            | R::ListDependenciesDetailed { .. }
            | R::ListExecutions { .. }
            | R::ListOperatorQuestions { .. }
            | R::ListProductDesignDocs { .. }
            | R::ListProducts
            | R::ListProjects { .. }
            | R::ListProposals { .. }
            | R::ListRevisions { .. }
            | R::ListRuns { .. }
            | R::ListTaskFieldAudit { .. }
            | R::ListTasks { .. }
            | R::GetFindingDispositionReport { .. }
            | R::GetAutomation { .. }
            | R::GetAutomationOpenTaskCount { .. }
            | R::GetAutomationState
            | R::GetCiBudget { .. }
            | R::GetCiRemediation { .. }
            | R::GetConflictHotspots { .. }
            | R::GetConflictResolution { .. }
            | R::GetCostWindowReport { .. }
            | R::GetExperimentOutcomes { .. }
            | R::GetQuotaCalibration { .. }
            | R::GetIdea { .. }
            | R::GetSolComparisonReport { .. }
            | R::GetStuckReport { .. }
            | R::GetTokenUsageRows(_)
            | R::GetTokenUsageSeries(_)
            | R::GetTopCostConsumers { .. }
            | R::GetWorkItemCostReport { .. }
            | R::GetWorkItemHistory { .. }
            | R::GitHubAuthStatus
            | R::ListAttentionMerges { .. }
            | R::ListAutomationDedupSuppressions { .. }
            | R::ListAutomationRuns { .. }
            | R::ListAutomationTasks { .. }
            | R::ListAutomations { .. }
            | R::ListCiRemediations { .. }
            | R::ListConflictResolutions { .. }
            | R::ListCoordinatorGuidance { .. }
            | R::ListEditorialActions { .. }
            | R::ListIdeas { .. }
            | R::ListPlannerRuns { .. }
            | R::ReadCiJobLog { .. }
            | R::TrunkStatus
            | R::DebugLiveStatusPipeline
            | R::ExecutionTranscript { .. }
            | R::GetCodexSolPercentage
            | R::GetDispatchConcurrency
            | R::GetDispatchFocus
            | R::GetDispatchState
            | R::GetDriverQuotaUsage { .. }
            | R::GetDriverTrafficSplit
            | R::GetHost { .. }
            | R::GetOffsiteBackup
            | R::GetReviewGuideContent { .. }
            | R::GetReviewGuideSummary { .. }
            | R::GetSelectedProduct
            | R::GetSettings
            | R::GetTaskRuntime { .. }
            | R::ListAttachmentsForWorkItem { .. }
            | R::ListEngineAttempts { .. }
            | R::ListFeatureFlags
            | R::ListHosts
            | R::ListLiveStatusDisabledSlots
            | R::TailRunTranscript { .. }
            | R::GetExecutionLaunchPrompt { .. }
            | R::GetEngineVersion
            | R::GetEngineHealth
            | R::GetConditions
            | R::GetEnginePoolConfig
            | R::ListHostedPaneStatuses
            | R::ListTmuxWorkerStatuses
            | R::ListWorkerLiveStates
            | R::MetricsListLive
            | R::MetricsShowLive { .. }
            | R::ProbeStatus { .. }
            | R::WorkerPoolSummary
            | R::WorkspacePoolSummary
            | R::GetCoordinatorConversation(_)
            | R::GetCoordinatorHandoff { redeliver: false }
            | R::GetPrStatus { refresh: false, .. }
    )
}

// Keep critical writes permanently human-only when ordinary event mutations open.
fn critical_write(request: &FrontendRequest) -> bool {
    use FrontendRequest as R;
    let critical = |priority: &Option<String>| priority.as_deref() == Some("critical");
    match request {
        R::UpdateWorkItem { patch, .. } => critical(&patch.priority),
        R::CreateTask { input } => critical(&input.priority),
        R::CreateChore { input } => critical(&input.priority),
        R::CreateInvestigation { input } => critical(&input.priority),
        R::CreateRevision { input } => critical(&input.priority),
        R::CreateManyTasks { input } => input.items.iter().any(|item| critical(&item.priority)),
        R::CreateManyChores { input } => input.items.iter().any(|item| critical(&item.priority)),
        R::ResolveCriticalPriorityRequest { .. } => true,
        _ => false,
    }
}
