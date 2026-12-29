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
        let presence = self.coordinator_presence(peer, peer_pid);
        let access = boss_protocol::request_contract(request).coordinator;
        let mut background_admitted = false;
        match access {
            CoordinatorAccess::InteractiveConditional
                if presence.interactive && targets_coordinator_permission_switch(request) =>
            {
                return Some(WorkerTierDenial {
                    verb: variant_name(request),
                    reason: WorkerTierDenialReason::HumanOnly,
                    message: format!(
                        "Coordinator sessions may not change the coordinator permission switch ({}); this action requires the human.",
                        boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG
                    ),
                    use_instead: None,
                });
            }
            CoordinatorAccess::Allow | CoordinatorAccess::HumanOnly if presence.background => {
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
                if matches!(request, R::GetGatekeeperPrFile { .. })
                    && !self
                        .feature_flags
                        .is_enabled(boss_feature_flags::BG_COORDINATOR_PR_FILE_READ_FLAG)
                {
                    return Some(WorkerTierDenial {
                    verb: variant_name(request),
                    reason: WorkerTierDenialReason::HumanOnly,
                    message:
                        "Background coordinator pull request file reads are disabled (`bg_coordinator_pr_file_read` is off)."
                            .to_owned(),
                    use_instead: None,
                });
                }
                background_admitted = background_read(request)
                    || (matches!(peer, PeerClass::BackgroundCoordinator)
                        && (matches!(request, R::ResolveGatekeeperEvent { .. })
                            || (gatekeeper::is_event_mutation(request)
                                && self
                                    .background
                                    .bg_coordinator_event
                                    .lock()
                                    .expect("background event mutex poisoned")
                                    .is_some()
                                && !critical_write(request)
                                && !matches!(request, R::RequestExecution { input } if input.force || input.bypass_dispatch_pause))));
            }
            _ => {}
        }
        let mut denial =
            self.coordinator_access_denial(presence, variant_name(request), access, background_admitted)?;
        // These human-only boundaries remain closed for background sessions.
        // Pending questions are resolved via ResolveGatekeeperEvent, never
        // AnswerOperatorQuestion. Everything else is denied by default until an
        // active-event transaction records its audit action.
        if denial.reason == WorkerTierDenialReason::BackgroundEventRequired
            && (critical_write(request)
                || matches!(
                    request,
                    R::MergeWhenReady { .. }
                        | R::FixNonBlockingReviewFindings { .. }
                        | R::FollowUpNonBlockingReviewFindings { .. }
                        | R::SetDispatchPaused { .. }
                        | R::Shutdown { .. }
                        | R::UnpopulateProject { .. }
                        | R::CreateProject { .. }
                        | R::RegisterAppSession
                        | R::RecreateCoordinator { .. }
                        | R::CoordinatorChat { .. }
                        | R::CoordinatorThreads { .. }
                        | R::ResearchWorkspace { .. }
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
                ))
        {
            denial = WorkerTierDenial::human_only(denial.verb);
        }
        Some(denial)
    }

    /// Which coordinator session, if any, a caller belongs to.
    pub(super) fn coordinator_presence(&self, peer: &PeerClass, peer_pid: Option<libc::pid_t>) -> CoordinatorPresence {
        // If kernel identity lookup fails while an unattended session exists,
        // do not let that session fall through to the legacy human surface.
        let background = matches!(peer, PeerClass::BackgroundCoordinator)
            || (peer_pid.is_none() && self.current_bg_coordinator_pid().is_some());
        // Worker and progression registrations take precedence over Boss
        // ancestry, so they must not inherit the interactive coordinator's
        // conditional permission here. They keep their own tier denials and
        // the contract-backed ancestry fallback in
        // `worker_tier_denial_for_peer`.
        let interactive = !background
            && !peer.is_agent()
            && (matches!(peer, PeerClass::Coordinator)
                || peer_pid.is_some_and(|pid| is_descendant_of_any(pid, &self.all_coordinator_pids())));
        CoordinatorPresence {
            background,
            interactive,
        }
    }

    /// The coordinator admission decision for one operation of the given
    /// access class, shared by the frontend socket and the client API.
    /// `background_admitted` says the unattended coordinator may run an
    /// `Allow` or `HumanOnly` operation (an allowlisted read or an audited
    /// event action).
    pub(super) fn coordinator_access_denial(
        &self,
        presence: CoordinatorPresence,
        verb: String,
        access: boss_protocol::CoordinatorAccess,
        background_admitted: bool,
    ) -> Option<WorkerTierDenial> {
        use boss_protocol::CoordinatorAccess;
        let CoordinatorPresence {
            background,
            interactive,
        } = presence;
        let (reason, message) = match access {
            CoordinatorAccess::InteractiveConditional if background => (
                WorkerTierDenialReason::HumanOnly,
                "This action requires the human; the background coordinator cannot authorize it.".to_owned(),
            ),
            CoordinatorAccess::InteractiveConditional
                if interactive
                    && !self
                        .feature_flags
                        .is_enabled(boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG) =>
            {
                (
                    WorkerTierDenialReason::HumanOnly,
                    format!(
                        "Coordinator sessions may not change runtime configuration while {} is switched off; this action requires the human.",
                        boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG
                    ),
                )
            }
            CoordinatorAccess::InteractiveConditional => return None,
            // The frontend socket also refuses these callers earlier, in its
            // worker-tier check.
            CoordinatorAccess::HumanOnly if interactive || (background && !background_admitted) => {
                return Some(WorkerTierDenial::human_only(verb));
            }
            CoordinatorAccess::Allow if background && !background_admitted => (
                WorkerTierDenialReason::BackgroundEventRequired,
                "Background mutations require an audited active event; this route is closed.".to_owned(),
            ),
            CoordinatorAccess::Allow | CoordinatorAccess::HumanOnly => return None,
        };
        Some(WorkerTierDenial {
            verb,
            reason,
            message,
            use_instead: None,
        })
    }
}

/// The coordinator session a caller belongs to; both false for a human.
#[derive(Clone, Copy)]
pub(super) struct CoordinatorPresence {
    background: bool,
    interactive: bool,
}

/// Whether a request names the coordinator permission switch itself. Only the
/// human may change that flag; every other flag is an ordinary runtime
/// configuration write for the interactive coordinator.
fn targets_coordinator_permission_switch(request: &FrontendRequest) -> bool {
    use FrontendRequest as R;
    matches!(
        request,
        R::SetFeatureFlag { name, .. } | R::UnsetFeatureFlag { name, .. }
            if name == boss_feature_flags::COORDINATOR_CONFIG_WRITES_FLAG
    )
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
            | R::GetGatekeeperPrFile { .. }
            | R::CommentsBannerState { .. }
            | R::CommentsGet { .. }
            | R::CommentsList { .. }
            | R::FindWorkItemsByPr { .. }
            | R::GetAttentionGroup { .. }
            | R::GetAttentionItem { .. }
            | R::GetAttentionReport { .. }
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
            | R::GetPrFileContents { .. }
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
            | R::GetMergeClickHistory { .. }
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
            | R::GetTokenUsageStageBreakdown(_)
            | R::GetTopCostConsumers { .. }
            | R::GetWorkItemCostReport { .. }
            | R::GetActivityFeed { .. }
            | R::GetWorkItemHistory { .. }
            | R::GetDoneHistory { .. }
            | R::GetWorkRepositoryUrls { .. }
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
            | R::PreviewDriverTrafficLevel { .. }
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
