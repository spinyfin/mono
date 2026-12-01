//! One `use` per name so rustfmt cannot reflow a shared brace list.
//! This is `wire.rs`'s import list; prune a name here when `wire.rs` stops using it.
pub(super) use crate::BoardRefusalAction;
pub(super) use crate::BoardRefusalCode;
pub(super) use crate::dispatch_focus::DispatchFocusAction;
pub(super) use crate::dispatch_focus::DispatchFocusState;
pub(super) use crate::engine_app::EngineToAppRequest;
pub(super) use crate::engine_app::EngineToAppResponse;
pub(super) use crate::health_wire::EngineHealthReport;
pub(super) use crate::host_registry_wire::HostSnapshot;
pub(super) use crate::hosted_pane_status::HostedPaneStatus;
pub(super) use crate::live_worker_state::LiveWorkerState;
pub(super) use crate::metrics_wire::MetricLiveEntry;
pub(super) use crate::tmux_worker_status::TmuxWorkerStatus;
pub(super) use crate::types::AddDependencyInput;
pub(super) use crate::types::AnswerAgentRun;
pub(super) use crate::types::Attention;
pub(super) use crate::types::AttentionGroup;
pub(super) use crate::types::AttentionMerge;
pub(super) use crate::types::Automation;
pub(super) use crate::types::AutomationDedupSuppression;
pub(super) use crate::types::AutomationPatch;
pub(super) use crate::types::AutomationRun;
pub(super) use crate::types::BackgroundWorkItem;
pub(super) use crate::types::BoardDropTarget;
pub(super) use crate::types::CiBudgetSnapshot;
pub(super) use crate::types::CiRemediation;
pub(super) use crate::types::CommentAnchor;
pub(super) use crate::types::CommentThreadEntry;
pub(super) use crate::types::CommentWithThread;
pub(super) use crate::types::CommentsBannerState;
pub(super) use crate::types::ConflictHotspotReport;
pub(super) use crate::types::ConflictResolution;
pub(super) use crate::types::ConflictRulesView;
pub(super) use crate::types::CoordinatorGuidanceView;
pub(super) use crate::types::CoordinatorHandoffAuthorizationDelivery;
pub(super) use crate::types::CoordinatorHandoffView;
pub(super) use crate::types::CreateAttentionInput;
pub(super) use crate::types::CreateAttentionItemInput;
pub(super) use crate::types::CreateAutomationInput;
pub(super) use crate::types::CreateChoreInput;
pub(super) use crate::types::CreateCommentInput;
pub(super) use crate::types::CreateDecisionInput;
pub(super) use crate::types::CreateExecutionInput;
pub(super) use crate::types::CreateIdeaInput;
pub(super) use crate::types::CreateInvestigationInput;
pub(super) use crate::types::CreateManyChoresInput;
pub(super) use crate::types::CreateManyTasksInput;
pub(super) use crate::types::CreateProductInput;
pub(super) use crate::types::CreateProjectInput;
pub(super) use crate::types::CreateRevisionInput;
pub(super) use crate::types::CreateRunInput;
pub(super) use crate::types::CreateTaskInput;
pub(super) use crate::types::Decision;
pub(super) use crate::types::DeferredScopeAttention;
pub(super) use crate::types::DependencyFilter;
pub(super) use crate::types::DesignDocContent;
pub(super) use crate::types::DesignDocTreeState;
pub(super) use crate::types::DispatchAdmission;
pub(super) use crate::types::DispatchPauseScope;
pub(super) use crate::types::DriverEffectiveRouting;
pub(super) use crate::types::DriverQuotaSnapshot;
pub(super) use crate::types::DriverTrafficSplit;
pub(super) use crate::types::EditorialAction;
pub(super) use crate::types::EngineAttemptListEntry;
pub(super) use crate::types::FollowupMemberOverride;
pub(super) use crate::types::GitHubAuthStateDto;
pub(super) use crate::types::GuideCommentDisposition;
pub(super) use crate::types::Idea;
pub(super) use crate::types::IdeaGraduationKind;
pub(super) use crate::types::IdeaPatch;
pub(super) use crate::types::LinkExternalRefInput;
pub(super) use crate::types::ListDependenciesInput;
pub(super) use crate::types::PrBodyView;
pub(super) use crate::types::PrStatusView;
pub(super) use crate::types::PrWorkItemMatch;
pub(super) use crate::types::ProbeDeliveryExpectation;
pub(super) use crate::types::ProbeDeliveryState;
pub(super) use crate::types::ProbeInterruptOutcome;
pub(super) use crate::types::ProbeResumeEvidence;
pub(super) use crate::types::Product;
pub(super) use crate::types::Project;
pub(super) use crate::types::ProposalKind;
pub(super) use crate::types::ProposalState;
pub(super) use crate::types::ProposalSubmissionError;
pub(super) use crate::types::RemoveDependencyInput;
pub(super) use crate::types::RequestExecutionInput;
pub(super) use crate::types::ResolveProjectDesignDocOutput;
pub(super) use crate::types::ResolvedComment;
pub(super) use crate::types::ReviewGuideAttempt;
pub(super) use crate::types::ReviewGuideSummary;
pub(super) use crate::types::ReviewGuideVersion;
pub(super) use crate::types::ReviseDocInput;
pub(super) use crate::types::ReviseDocOutcome;
pub(super) use crate::types::SelectedProductState;
pub(super) use crate::types::SetProductEditorialRulesInput;
pub(super) use crate::types::SetProductExternalTrackerInput;
pub(super) use crate::types::SetProjectDesignDocInput;
pub(super) use crate::types::SetTaskDocPointerInput;
pub(super) use crate::types::Task;
pub(super) use crate::types::TaskRuntime;
pub(super) use crate::types::TranscriptSegment;
pub(super) use crate::types::WorkAttachment;
pub(super) use crate::types::WorkAttentionItem;
pub(super) use crate::types::WorkComment;
pub(super) use crate::types::WorkExecution;
pub(super) use crate::types::WorkItem;
pub(super) use crate::types::WorkItemDependency;
pub(super) use crate::types::WorkItemDependencyDetail;
pub(super) use crate::types::WorkItemDependencyView;
pub(super) use crate::types::WorkItemPatch;
pub(super) use crate::types::WorkRun;
pub(super) use crate::types::WorkerContextBundle;
pub(super) use crate::types::WorkerProposal;

pub(super) fn default_pool_size() -> i64 {
    1
}

/// Serde default for [`super::FrontendRequest::ProbeRun`]'s `interrupt` field.
///
/// `true`, so a payload written before the field existed gets the
/// interrupting behaviour rather than the old wait-for-a-boundary one. That
/// direction is deliberate: the boundary-only path is the one that silently
/// lost probes, so an unspecified request must not opt into it by accident.
pub(super) fn default_probe_interrupt() -> bool {
    true
}
pub(super) use crate::types::WorkerTierDenial;
