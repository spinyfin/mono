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
                                && !matches!(request, R::RequestExecution { input } if input.force || input.bypass_dispatch_pause))
                            // Asking is not setting: only the app confirms.
                            || (matches!(
                                request,
                                R::RequestCriticalPriority {
                                    ask: None,
                                    reason: Some(_),
                                    ..
                                }
                            ) && self
                                .feature_flags
                                .is_enabled(&crate::flags::COORDINATOR_CRITICAL_SUGGESTIONS)
                                && self
                                    .background
                                    .bg_coordinator_event
                                    .lock()
                                    .expect("background event mutex poisoned")
                                    .is_some())));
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

/// Deliberate read allowlist, independent of replay safety or queue selection.
/// In particular, a setter being idempotent never makes it a background read.
fn background_read(request: &FrontendRequest) -> bool {
    boss_protocol::rpc::background_read(request)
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
