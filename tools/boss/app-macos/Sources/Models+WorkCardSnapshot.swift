import Foundation

// ===========================================================================
// Slim Equatable snapshot of everything `WorkBoardCardView` renders.
//
// Phase 1 of `tools/boss/docs/designs/boss-ui-performance-improvements.md`
// (entry 4). Holds the subset of `WorkTask` fields the card body reads, the
// already-resolved per-card context the card's render state supplies, and the
// booleans that today are recomputed inside `body` / `WorkBoardCardItem`
// (`isDispatchPending`, `isResolvingConflicts`, `isRemediatingCI`,
// `isAIReviewing`, per-badge visibility). Closures stay outside the
// snapshot — only the presence booleans that gate their buttons land here.
//
// Consumed by `WorkBoardCardView` (entry 5 wires `.equatable()` over this
// type). Unit tests assert that two `WorkTask`s differing only in
// non-rendered fields produce equal snapshots, and that every rendered
// field participates in equality.
// ===========================================================================

/// Slim rollup row for nested revisions shown under a parent card. Mirrors
/// the fields `RevisionRollupLine` reads off a revision `WorkTask`.
struct WorkCardRevisionRollup: Equatable, Identifiable {
    let id: String
    let revisionSeq: Int?
    let name: String
    let revisionParentPrUrl: String?
    let blockedReason: String?
    let isLive: Bool

    init(
        id: String,
        revisionSeq: Int?,
        name: String,
        revisionParentPrUrl: String?,
        blockedReason: String? = nil,
        isLive: Bool = false
    ) {
        self.id = id
        self.revisionSeq = revisionSeq
        self.name = name
        self.blockedReason = blockedReason
        self.revisionParentPrUrl = revisionParentPrUrl
        self.isLive = isLive
    }

    init(
        revision: WorkTask,
        runtime: WorkTaskRuntime? = nil,
        liveState: WorkerLiveState? = nil
    ) {
        self.blockedReason = revision.status == "blocked" ? revision.blockedReason : nil
        self.id = revision.id
        self.revisionSeq = revision.revisionSeq
        self.name = revision.name
        self.revisionParentPrUrl = revision.revisionParentPrUrl
        self.isLive = Self.isExecutionLiveOrQueued(
            revision: revision,
            runtime: runtime,
            liveState: liveState
        )
    }

    /// True only when the revision has a live or queued execution according to
    /// the engine's current runtime/worker state. Completed `in_review` and
    /// `done` revisions without an active or queued execution render settled.
    static func isExecutionLiveOrQueued(
        revision: WorkTask,
        runtime: WorkTaskRuntime?,
        liveState: WorkerLiveState?
    ) -> Bool {
        if let executionStatus = runtime?.executionStatus {
            if ["running", "waiting_human"].contains(executionStatus)
                || WorkCardLiveStatus.isPendingExecution(runtime) {
                return true
            }
            return false
        }
        if liveState != nil {
            return true
        }
        return revision.status == "active" || (revision.status == "todo" && revision.autostart)
    }
}

/// Already-resolved per-card inputs the card's render state has computed
/// before building a [[WorkCardSnapshot]]. Closures (open terminal, merge
/// when ready, design-doc open, badge hover, deferred-scope actions) are
/// intentionally absent — only the presence flags that gate them appear
/// on the snapshot.
struct WorkCardSnapshotContext: Equatable {
    var column: WorkBoardColumnKey
    var reviewGuideRequestInFlight: Bool = false
    var reviewGuideRequestError: String? = nil
    var automationBadge: AutomationProvenancePresentation? = nil
    var projectName: String?
    /// Product git remote used to build an origin PR URL from
    /// `WorkTask.originPrNumber` when the origin task has no repo info.
    var productRepoURL: String? = nil
    /// Origin task's per-item repo override, when resolved in the same product.
    var originRepoRemoteURL: String? = nil
    /// Origin task's own PR URL, when resolved in the same product.
    var originPRURL: String? = nil
    var isSelected: Bool = false
    var runtime: WorkTaskRuntime? = nil
    var liveState: WorkerLiveState? = nil
    /// Unified attached workers for the worker icon and popover: the row's
    /// own execution, in-progress revision workers, and review-batch members.
    /// When empty, `WorkCardStatus` falls back to `liveState` alone.
    var attachedWorkers: [WorkerLiveState] = []
    var workerCheck: LiveWorkerStateStore.CheckState? = nil
    var prCheck: LiveWorkerStateStore.CheckState? = nil
    var dispatchWaitBlocker: DispatchWaitBlocker? = nil
    var dispatchFailures: [DispatchFailureAttempt] = []
    /// Pre-resolved free-text live-status subtitle. Callers compute any
    /// time-relative phrasing (dispatch retry / wait-since) before
    /// building so the snapshot itself stays pure / Equatable-stable.
    var liveStatus: String? = nil
    /// Exact timestamp rendered inside `liveStatus` (and its hover label),
    /// produced alongside `liveStatus` by `WorkCardLiveStatus.resolveDetail`.
    var liveStatusTimestamp: WorkCardLiveStatus.ResolvedTimestamp? = nil
    var liveStatusActivity: WorkerActivity? = nil
    var liveStatusLastEventAt: String? = nil
    var blockedBy: String? = nil
    var isAutoBlocked: Bool = false
    /// Used only to precompute `autoBlockTooltip`; not stored on the
    /// snapshot (prereq-id churn must not re-eval when the tooltip is
    /// unchanged).
    var gatingPrereqs: [WorkDependencyRow] = []
    var repoChip: RepoChipPresentation? = nil
    var showsCIAutoFixedBadge: Bool = false
    var ciFailureBadge: CiFailureBadge? = nil
    var ciRepairStatus: String? = nil
    var isFrontierHighlighted: Bool = false
    var designDocPresentation: ProjectDesignDocAffordancePresentation? = nil
    var externalRefLink: ExternalRefLinkPresentation? = nil
    var ambiguousRepoNames: Set<String> = []
    var inReviewRevisions: [WorkCardRevisionRollup] = []
    var parentShortID: Int? = nil
    var deferredScopeItems: [DeferredScopeAttention] = []
    var deferredScopeActionInFlightIDs: Set<String> = []
    /// Pre-resolved "Parked · <relative time> · <reason>" chip for a parked
    /// card (time-relative text is fixed here so the snapshot stays pure).
    var parked: ParkedChipPresentation? = nil
    /// An answer to this card's open question is awaiting the engine's
    /// reply (`ChatViewModel.operatorAnswerInFlightByTaskID`).
    var operatorAnswerInFlight: Bool = false
    /// Why the last answer attempt was refused, if it was.
    var operatorAnswerError: String? = nil
    /// Explicit `trigger_pr_review` request is in flight for this card.
    var aiReviewStartInFlight: Bool = false
    /// Plain-language error from the last `trigger_pr_review` attempt.
    var aiReviewStartError: String? = nil
    /// Engine admitted an explicit review start (`pr_review_triggered`),
    /// awaiting the board update to `review_queued` / `reviewing`.
    var aiReviewStartQueued: Bool = false
    /// True when the caller will supply an `onOpenTerminal` closure.
    var showsTerminalButton: Bool = false
    var terminalTooltip: String = "Open terminal on PR branch"
    /// True when the caller will supply an `onMergeWhenReady` closure.
    var showsMergeWhenReady: Bool = false
    /// Board chrome style captured into the equatable snapshot so
    /// `.equatable()` re-evaluates card bodies when the user flips
    /// `boss.kanban.boardStyle` (an `@Environment` read alone is
    /// invisible to `WorkBoardCardView.==` and would leave mounted
    /// cards on stale fill/border/shadow).
    var boardStyle: KanbanBoardStyle = .productDefault
}

/// Equatable value type holding exactly the fields `WorkBoardCardView`
/// renders, plus the booleans recomputed today inside body / item.
struct WorkCardSnapshot: Equatable {
    let statuses: [WorkCardStatus]
    // MARK: - Identity / drag

    let id: String

    // MARK: - Rendered WorkTask fields

    let kind: String
    let name: String
    let status: String
    let priority: String
    let tags: [String]
    let effortLevel: String?
    let reasoning: String?
    let deferred: Bool
    let humanDriven: Bool
    /// Set on a person's task whose description holds a checklist.
    let checklistProgress: MarkdownTaskProgress?
    let shortID: Int?
    let prURL: String?
    let originPrUrl: String?
    let revisionParentPrUrl: String?
    let revisionSeq: Int?
    let createdVia: String
    let hasInProgressRevision: Bool
    let inRevisionBlockedOnly: Bool
    let inProgressRevisionStatus: StatusReasonSummary?
    let blockedStatusSummary: StatusReasonSummary?
    let hasInProgressCiFixRevision: Bool
    let ciContinuation: String?
    let hasAttachments: Bool
    let sourceAutomationId: String?
    let automationBadge: AutomationProvenancePresentation?
    /// Engine-origin badge for revision cards (`nil` when operator-driven).
    let engineRevisionOrigin: EngineRevisionOrigin?

    // MARK: - Resolved context

    let projectName: String?
    let isSelected: Bool
    let activityState: AgentActivityState?
    let assignedSlotId: Int?
    var assignedWorkerName: String? = nil
    let dispatchWaitBlocker: DispatchWaitBlocker?
    let dispatchFailures: [DispatchFailureAttempt]
    let liveStatus: String?
    var scheduledReason: String? = nil
    var scheduledAt: Int64? = nil
    var scheduledAction: String = "resumes"
    var liveStatusTooltip: String? = nil
    var liveStatusTimestamp: WorkCardLiveStatus.ResolvedTimestamp? = nil
    let liveStatusActivity: WorkerActivity?
    let liveStatusLastEventAt: String?
    let blockedBy: String?
    let isAutoBlocked: Bool
    let autoBlockTooltip: String
    /// Engine-written reason the card is blocked or stalled in Review
    /// (`WorkTask.reviewBlockedReason`); carried for Review cards and for Doing
    /// cards held in PendingReview behind a stalled reviewer.
    let reviewBlockedReason: String?
    let reviewCardSummary: String?
    let repoChip: RepoChipPresentation?
    let ciFailureBadge: CiFailureBadge?
    let isFrontierHighlighted: Bool
    let designDocPresentation: ProjectDesignDocAffordancePresentation?
    let ciRequiredState: String?
    let ciRequiredDetail: String?
    let reviewRequiredState: String?
    let reviewRequiredDetail: String?
    let mergeQueueState: String?
    let mergeQueueDetail: String?
    let mergeBlockingState: WorkMergeBlockingState?
    let prMergeableState: String?
    let conflictResolutionDeferred: Bool
    let externalRefLink: ExternalRefLinkPresentation?
    /// Review-card guide affordance, derived from `task.reviewGuideLifecycle`
    /// / `reviewGuideReadableVersionId`. Only rendered in Review (matching
    /// `ciRequiredState`'s gating) — task detail/popover reads the two raw
    /// `WorkTask` fields directly instead, so the affordance stays reachable
    /// once the card leaves Review.
    let reviewGuidePresentation: ReviewGuideCardPresentation?
    var reviewGuideSkipReason: String? = nil
    let ambiguousRepoNames: Set<String>
    let inReviewRevisions: [WorkCardRevisionRollup]
    let parentShortID: Int?
    let terminalTooltip: String
    let deferredScopeItems: [DeferredScopeAttention]
    let deferredScopeActionInFlightIDs: Set<String>
    /// The inline question and answer controls for Review cards, including
    /// coordinator-raised decisions whose task continues without a hold.
    let operatorQuestion: OperatorQuestionPresentation?
    /// Card fill / border / shadow chrome (see `KanbanBoardStyle`).
    let boardStyle: KanbanBoardStyle

    // MARK: - Lane / activity booleans (recomputed today in WorkBoardCardItem)

    let isDispatchPending: Bool
    let isResolvingConflicts: Bool
    let isRemediatingCI: Bool
    let isAIReviewing: Bool

    // MARK: - Precomputed badge / section visibility

    /// Orange lock next to the title when the card is blocked and not mid
    /// conflict/CI remediation.
    let showsBlockedLock: Bool
    let showsHighPriorityChip: Bool
    /// Solid red `CRIT` capsule for the human-only `critical` priority —
    /// distinct from the tinted `H` chip because this is the one level
    /// that changes dispatch behaviour (see `WorkPriority.critical`).
    let showsCriticalPriorityChip: Bool
    let showsEffortChip: Bool
    let showsReasoningChip: Bool
    let showsDeferredBadge: Bool
    /// Non-nil for a parked card; drives the chip and, when the card still
    /// has a live execution, the "finishing current run" sub-label.
    let parked: ParkedChipPresentation?
    let showsHumanDrivenBadge: Bool
    let showsProjectBadge: Bool
    let aiReviewState: String?
    let aiReviewBadge: AIReviewBadgePresentation?
    let aiReviewFindingsRevisionId: String?
    let showsResolvingConflictsBadge: Bool
    let showsResolvingCIBadge: Bool
    /// Precomputed `WorkBlockedBadge.badgeText` (nil collapses the chip).
    let blockedBadgeText: String?
    let blockedBadgeTooltip: String?
    let blockedBadgeHasMoreInfo: Bool
    /// True when the blocked chip is the Dependency variant (hover → frontier).
    let isDependencyBlockedBadge: Bool
    let showsAutoBlockedChain: Bool
    let showsCIFailureChip: Bool
    let showsRepoChip: Bool
    let showsAutomationBadge: Bool
    let showsPlannerStagedBadge: Bool
    let showsExternalRefLink: Bool
    let showsDesignDocAffordance: Bool
    /// True when this card has evidence to show in the screenshot viewer —
    /// directly reflects `task.hasAttachments`. Mirrors
    /// `showsDesignDocAffordance`'s shape: no extra column-based gating,
    /// the engine already resolved eligibility.
    let showsAttachmentsAffordance: Bool
    let showsTerminalButton: Bool
    let showsMergeWhenReady: Bool
    let showsDeferredScopeBadge: Bool
    let hasTagChips: Bool
    let hasLiveStatus: Bool
    let hasPRRow: Bool
    let hasReviewRow: Bool
    /// Origin-PR row (`from repo#n`) when `origin_pr_number` resolves to a
    /// URL that is not the item's own `prURL`.
    let hasOriginPRRow: Bool
    /// Second PR row for a revision whose parent PR differs from its own.
    let hasRevisionParentPRRow: Bool
    /// Standalone trailing short-id row when there is no PR URL.
    let hasStandaloneShortID: Bool
    let hasInReviewRevisions: Bool
    /// Orange blocked chrome (background + border) when not remediating.
    let showsBlockedChrome: Bool

    // MARK: - Builder

    /// Engine merge-handoff wait codes. These produce the generic
    /// "Waiting — …" line on Review cards; the merge-blocking status
    /// outranks them. Live worker/dispatch waits use other codes.
    static func isMergeHandoffWait(_ reason: String?) -> Bool {
        switch reason {
        case "review_complete", "conflict_deferred", "awaiting_merge":
            return true
        default:
            return false
        }
    }

    private static func reviewNextAction(task: WorkTask, context: WorkCardSnapshotContext) -> String? {
        guard context.column == .review, task.prURL != nil, !task.isInMergingSection,
              !task.hasInProgressRevision, !task.aiReviewing,
              !context.aiReviewStartQueued, !context.aiReviewStartInFlight,
              task.aiReviewState == "review_not_required" else { return nil }
        switch task.aiReviewBadge?.skipGateOutcome {
        case "skipped_cycle_cap": return "Automatic review limit reached — start review"
        case "skipped_noop": return "Change skipped by automatic review — start review"
        default: return "No AI review scheduled for this head — start review"
        }
    }

    /// Build a snapshot from a `WorkTask` plus its resolved card context.
    static func build(task: WorkTask, context: WorkCardSnapshotContext) -> WorkCardSnapshot {
        let column = context.column

        let isDispatchPending = task.status == "todo" && task.autostart
        let isResolvingConflicts = column == .doing
            && task.status == "blocked"
            && task.blockedReason == "merge_conflict"
        let isRemediatingCI = column == .doing
            && task.status == "blocked"
            && task.blockedReason == "ci_failure"
        let isAIReviewing = column == .doing
            && task.aiReviewing
            && task.status == "active"

        // A question card lives in Review even while its worker is still
        // attached; keep its activity indicator and slot visible there.
        let showsLiveWorker = column == .doing
            || (column == .review && task.operatorQuestion != nil && context.liveState != nil)
        let activityState: AgentActivityState? = showsLiveWorker
            ? .forDoingCard(
                runtime: context.runtime,
                liveState: context.liveState,
                isDispatchPending: isDispatchPending,
                isResolvingConflicts: isResolvingConflicts,
                isRemediatingCI: isRemediatingCI,
                isAIReviewing: isAIReviewing,
                aiReviewStage: task.aiReviewStage)
            : nil

        let assignedSlotId: Int? = showsLiveWorker ? context.liveState?.slotId : nil

        // Live-status subtitle is pre-resolved by the caller (may include
        // time-relative phrasing). Activity / last-event fall back to the
        // live worker state when the caller left them nil — matching the
        // non-pending path in `WorkBoardCardItem`.
        // Merge progress and ended requests live in the Merge status popover.
        let contextLiveStatus = Self.isMergeHandoffWait(context.runtime?.dispatchWaitReason)
            ? nil : context.liveStatus
        let liveStatus = contextLiveStatus ?? reviewNextAction(task: task, context: context)
        let liveStatusActivity: WorkerActivity? = {
            if isDispatchPending { return nil }
            if let explicit = context.liveStatusActivity { return explicit }
            return column == .doing ? context.liveState?.activity : nil
        }()
        let liveStatusLastEventAt: String? = {
            if isDispatchPending { return nil }
            if let explicit = context.liveStatusLastEventAt { return explicit }
            return column == .doing ? context.liveState?.lastEventAt : nil
        }()

        let inMerging = task.isInMergingSection
        let ciRequiredState: String? = (column == .review || inMerging)
            ? (task.ciRequiredState ?? "in_progress")
            : nil
        let ciRequiredDetail: String? = (column == .review || inMerging) ? task.ciRequiredDetail : nil
        let reviewRequiredState: String? = column == .review ? task.reviewRequiredState : nil
        let reviewRequiredDetail: String? = column == .review ? task.reviewRequiredDetail : nil
        let taskGuideActive = task.reviewGuideLifecycle == "queued" || task.reviewGuideLifecycle == "generating"
        let effectiveGuideRequestError = taskGuideActive ? nil : context.reviewGuideRequestError
        let reviewGuidePresentation: ReviewGuideCardPresentation? = (column == .review || context.reviewGuideRequestInFlight)
            ? ReviewGuideCardPresentation.from(
                lifecycle: context.reviewGuideRequestInFlight ? "generating" : (effectiveGuideRequestError != nil ? "failed" : task.reviewGuideLifecycle),
                readableVersionId: task.reviewGuideReadableVersionId,
                staleSource: task.reviewGuideStaleSource ?? false,
                error: effectiveGuideRequestError ?? task.reviewGuideError,
                canGenerate: task.isEligibleForReviewGuide
            )
            : nil
        let reviewGuideSkipReason: String? = (
            column == .review
                && !context.reviewGuideRequestInFlight
                && task.reviewGuideReadableVersionId == nil
                && !(task.prURL?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
        ) ? task.reviewGuideSkipReason : nil
        let mergeQueueState: String? = inMerging ? task.mergeQueueState : nil
        let mergeQueueDetail: String? = inMerging ? task.mergeQueueDetail : nil

        // Gated on the effective column, not just the task: an optimistic
        // drag out of Review must not leave answer buttons in another lane.
        let operatorQuestion: OperatorQuestionPresentation? = {
            guard column == .review, let question = task.operatorQuestion else { return nil }
            return OperatorQuestionPresentation(
                question: question,
                answerInFlight: context.operatorAnswerInFlight,
                errorMessage: context.operatorAnswerError
            )
        }()

        let blockedBadgeText = WorkBlockedBadge.badgeText(for: task)
        let blockedBadgeTooltip = WorkBlockedBadge.badgeTooltip(for: task)
        let blockedBadgeHasMoreInfo = WorkBlockedBadge.hasMoreInfo(for: task)
        let isDependencyBlockedBadge = blockedBadgeText
            == WorkBlockedBadge.label(forReason: "dependency")
            || WorkBlockedBadge.isAnsweredAndWaiting(task)

        let autoBlockTooltip: String = {
            guard !context.gatingPrereqs.isEmpty else {
                return "Auto-blocked by dependencies"
            }
            let summary = context.gatingPrereqs
                .map { "\($0.title) (\($0.status.replacingOccurrences(of: "_", with: " ")))" }
                .joined(separator: ", ")
            return "Gated by: \(summary)"
        }()

        let chips = WorkCardChipPresence(task: task)
        let projectNameNonEmpty = context.projectName
            .map { !$0.isEmpty }
            ?? false
        let prURLNonEmpty = task.prURL.map { !$0.isEmpty } ?? false
        let tagChips = WorkTagPresentation.chips(for: task.tags)
        let recoveryAt = context.liveState?.recoveryResumeAt
        let queuedRetryAt = context.runtime?.queuedDisplay?.tooltipTimes
            .first { $0.label == "Next dispatch attempt:" }?.epoch
        let pendingRetryAt = WorkCardLiveStatus.isPendingExecution(context.runtime)
            ? queuedRetryAt ?? context.runtime?.dispatchNotBefore.flatMap(Int64.init) : nil
        let pendingRetryReason = pendingRetryAt.flatMap { _ in
            liveStatus.map { text in
                text.range(of: " — next attempt ", options: .backwards)
                    .map { String(text[..<$0.lowerBound]) } ?? text
            }
        }
        let reviewRetryAt = context.liveState?.recoveryStatus == nil
            && !WorkCardLiveStatus.isPendingExecution(context.runtime)
            ? context.runtime?.dispatchNotBefore.flatMap(Int64.init) : nil
        let liveStatusNonEmpty = liveStatus.map { !$0.isEmpty } ?? false

        let showsDesignDoc = context.designDocPresentation != nil

        // Revision parent PR row only when it points somewhere different
        // from the card's own PR (avoids the #1829 double-link).
        let hasRevisionParentPRRow: Bool = {
            guard task.kind == "revision",
                  let parentPR = task.revisionParentPrUrl,
                  !parentPR.isEmpty
            else { return false }
            if let own = task.prURL, sameGitHubPR(own, parentPR) {
                return false
            }
            return true
        }()

        let originPrUrl = resolveOriginPRURL(
            for: task,
            originRepoRemoteURL: context.originRepoRemoteURL,
            originPRURL: context.originPRURL,
            productRepoURL: context.productRepoURL
        )
        let hasOriginPRRow = originPrUrl != nil

        let engineConflictChip = task.mergeBlockingState.map { MergeBlockingKind.conveysConflict($0.kind) } ?? false
        // Engine merge-blocking chips replace the legacy resolving/conflict
        // chips that would say the same thing.
        let showsResolvingConflicts = isResolvingConflicts && !engineConflictChip
        let showsResolvingCI = !isResolvingConflicts && isRemediatingCI
        // Blocked badge is mutually exclusive with the resolving chips and
        // with an engine conflict chip that already names the same state.
        let showsBlockedBadge = !isResolvingConflicts
            && !isRemediatingCI
            && blockedBadgeText != nil
            && !(engineConflictChip && task.blockedReason == "merge_conflict")

        return WorkCardSnapshot(
            statuses: WorkCardStatus.build(task: task, context: context),
            id: task.id,
            kind: task.kind,
            name: task.name,
            status: task.status,
            priority: task.priority,
            tags: task.tags,
            effortLevel: task.effortLevel,
            reasoning: task.reasoning,
            deferred: task.deferred,
            humanDriven: task.humanDriven,
            checklistProgress: task.humanDriven ? MarkdownTaskItems.progress(of: task.description) : nil,
            shortID: task.shortID,
            prURL: task.prURL,
            originPrUrl: originPrUrl,
            revisionParentPrUrl: task.revisionParentPrUrl,
            revisionSeq: task.revisionSeq,
            createdVia: task.createdVia,
            hasInProgressRevision: task.hasInProgressRevision,
            inRevisionBlockedOnly: task.inRevisionBlockedOnly,
            inProgressRevisionStatus: task.inProgressRevisionStatus,
            blockedStatusSummary: task.blockedStatusSummary,
            hasInProgressCiFixRevision: task.hasInProgressCiFixRevision,
            ciContinuation: task.ciContinuation,
            hasAttachments: task.hasAttachments,
            sourceAutomationId: task.sourceAutomationId,
            automationBadge: context.automationBadge,
            engineRevisionOrigin: EngineRevisionOrigin(createdVia: task.createdVia),
            projectName: context.projectName,
            isSelected: context.isSelected,
            activityState: activityState,
            assignedSlotId: assignedSlotId,
            assignedWorkerName: assignedSlotId == nil ? nil : context.liveState?.displayName,
            dispatchWaitBlocker: context.dispatchWaitBlocker,
            dispatchFailures: context.dispatchFailures,
            liveStatus: liveStatus,
            scheduledReason: recoveryAt != nil ? context.liveState?.recoveryReason
                : pendingRetryReason ?? (reviewRetryAt != nil ? context.runtime?.dispatchWaitLabel : nil),
            scheduledAt: recoveryAt ?? pendingRetryAt ?? reviewRetryAt,
            scheduledAction: recoveryAt != nil ? "resumes" : "retries",
            liveStatusTooltip: liveStatus != nil
                && WorkCardLiveStatus.isPendingExecution(context.runtime)
                && WorkCardLiveStatus.isQueued(task: task, runtime: context.runtime)
                && !isAIReviewing
                && (context.liveState?.recoveryStatus?.isEmpty ?? true)
                ? context.runtime?.queuedDisplay?.tooltip : nil,
            liveStatusTimestamp: contextLiveStatus != nil ? context.liveStatusTimestamp : nil,
            liveStatusActivity: liveStatusActivity,
            liveStatusLastEventAt: liveStatusLastEventAt,
            blockedBy: context.blockedBy,
            isAutoBlocked: context.isAutoBlocked,
            autoBlockTooltip: autoBlockTooltip,
            reviewBlockedReason: column == .review || column == .doing ? task.reviewBlockedReason : nil,
            reviewCardSummary: task.reviewCardSummary,
            repoChip: context.repoChip,
            ciFailureBadge: context.ciFailureBadge,
            isFrontierHighlighted: context.isFrontierHighlighted,
            designDocPresentation: context.designDocPresentation,
            ciRequiredState: ciRequiredState,
            ciRequiredDetail: ciRequiredDetail,
            reviewRequiredState: reviewRequiredState,
            reviewRequiredDetail: reviewRequiredDetail,
            mergeQueueState: mergeQueueState,
            mergeQueueDetail: mergeQueueDetail,
            mergeBlockingState: task.mergeBlockingState,
            prMergeableState: task.prMergeableState,
            conflictResolutionDeferred: task.conflictResolutionDeferred,
            externalRefLink: context.externalRefLink,
            reviewGuidePresentation: reviewGuidePresentation,
            reviewGuideSkipReason: reviewGuideSkipReason,
            ambiguousRepoNames: context.ambiguousRepoNames,
            inReviewRevisions: context.inReviewRevisions,
            parentShortID: context.parentShortID,
            terminalTooltip: context.terminalTooltip,
            deferredScopeItems: context.deferredScopeItems,
            deferredScopeActionInFlightIDs: context.deferredScopeActionInFlightIDs,
            operatorQuestion: operatorQuestion,
            boardStyle: context.boardStyle,
            isDispatchPending: isDispatchPending,
            isResolvingConflicts: isResolvingConflicts,
            isRemediatingCI: isRemediatingCI,
            isAIReviewing: isAIReviewing,
            showsBlockedLock: task.status == "blocked"
                && !isResolvingConflicts
                && !isRemediatingCI,
            showsHighPriorityChip: chips.showsHighPriority,
            showsCriticalPriorityChip: chips.showsCriticalPriority,
            showsEffortChip: chips.effortLevel != nil,
            showsReasoningChip: chips.showsReasoning,
            showsDeferredBadge: chips.showsDeferred,
            parked: context.parked,
            showsHumanDrivenBadge: chips.showsHumanDriven,
            showsProjectBadge: projectNameNonEmpty,
            aiReviewState: prURLNonEmpty || hasRevisionParentPRRow ? task.aiReviewState : nil,
            aiReviewBadge: prURLNonEmpty || hasRevisionParentPRRow ? task.aiReviewBadge : nil,
            aiReviewFindingsRevisionId: prURLNonEmpty || hasRevisionParentPRRow ? task.aiReviewFindingsRevisionId : nil,
            showsResolvingConflictsBadge: showsResolvingConflicts,
            showsResolvingCIBadge: showsResolvingCI,
            blockedBadgeText: showsBlockedBadge ? blockedBadgeText : nil,
            blockedBadgeTooltip: showsBlockedBadge ? blockedBadgeTooltip : nil,
            blockedBadgeHasMoreInfo: showsBlockedBadge && blockedBadgeHasMoreInfo,
            isDependencyBlockedBadge: showsBlockedBadge && isDependencyBlockedBadge,
            showsAutoBlockedChain: context.isAutoBlocked,
            showsCIFailureChip: context.ciFailureBadge != nil && !isRemediatingCI,
            showsRepoChip: context.repoChip != nil,
            showsAutomationBadge: task.sourceAutomationId != nil,
            showsPlannerStagedBadge: task.isPlannerStaged,
            showsExternalRefLink: context.externalRefLink != nil,
            showsDesignDocAffordance: showsDesignDoc,
            showsAttachmentsAffordance: task.hasAttachments,
            showsTerminalButton: context.showsTerminalButton,
            showsMergeWhenReady: context.showsMergeWhenReady,
            showsDeferredScopeBadge: !context.deferredScopeItems.isEmpty,
            hasTagChips: !tagChips.labels.isEmpty,
            hasLiveStatus: liveStatusNonEmpty,
            hasPRRow: prURLNonEmpty,
            // Match pre-snapshot semantics (`task.prURL != nil` rather
            // than non-empty): an empty-string prURL still reserved the
            // review-indicator row when review state was present.
            hasReviewRow: task.prURL != nil && reviewRequiredState != nil,
            hasOriginPRRow: hasOriginPRRow,
            hasRevisionParentPRRow: hasRevisionParentPRRow,
            hasStandaloneShortID: !prURLNonEmpty && task.shortID != nil,
            hasInReviewRevisions: !context.inReviewRevisions.isEmpty,
            showsBlockedChrome: !isResolvingConflicts
                && !isRemediatingCI
                && task.status == "blocked"
        )
    }
}

// ===========================================================================
// Pre-resolved free-text live-status subtitle for a kanban card.
//
// Built by the card's render state before [[WorkCardSnapshot.build]] so
// time-relative phrasing is fixed at snapshot construction and the
// snapshot stays pure / Equatable-stable (design entry 6 — observation
// detach). Cards no longer re-resolve this from `LiveWorkerStateStore`.
// ===========================================================================

enum WorkCardLiveStatus {
    /// The exact engine timestamp rendered inside a live-status subtitle,
    /// paired with a label for the hover tooltip (e.g. `"Waiting since"`,
    /// `"Not before"`, `"Until"`).
    struct ResolvedTimestamp: Equatable {
        let label: String
        let raw: String

        var tooltipLine: String? {
            guard let absolute = FriendlyDate.absolute(raw) else { return nil }
            return "\(label): \(absolute)"
        }
    }

    /// Resolved live-status subtitle paired with the exact timestamp (if any)
    /// that the visible text actually renders.
    struct Resolved: Equatable {
        let text: String
        let timestamp: ResolvedTimestamp?
    }

    /// Free-text live-status subtitle for a Doing-lane card, or `nil`
    /// when the card should show no status line (other columns; mid
    /// conflict/CI remediation / AI-review; no live signal).
    ///
    /// `now` is injectable so unit tests can freeze relative-time labels
    /// (`AutomationTime.relative` / dispatch retry countdown).
    static func resolve(
        task: WorkTask,
        column: WorkBoardColumnKey,
        runtime: WorkTaskRuntime?,
        liveState: WorkerLiveState?,
        isNextUp: Bool = false,
        ciRepairStatus: String? = nil,
        now: Date = Date()
    ) -> String? {
        resolveDetail(
            task: task,
            column: column,
            runtime: runtime,
            liveState: liveState,
            isNextUp: isNextUp,
            ciRepairStatus: ciRepairStatus,
            now: now
        )?.text
    }

    /// Resolves both the visible live-status subtitle and the exact engine
    /// timestamp that subtitle renders (`nil` when the text carries no time).
    static func resolveDetail(
        task: WorkTask,
        column: WorkBoardColumnKey,
        runtime: WorkTaskRuntime?,
        liveState: WorkerLiveState?,
        isNextUp: Bool = false,
        ciRepairStatus: String? = nil,
        now: Date = Date()
    ) -> Resolved? {
        if !["running", "claimed", "waiting_human"].contains(runtime?.executionStatus ?? "") {
            if let caption = declaredIncompleteCaption(task: task) {
                return Resolved(text: caption, timestamp: nil)
            }
            // A card held for CI has no worker to describe; without this it
            // would read as one that is waiting for a slot.
            if column == .doing, let caption = ciContinuationCaption(task: task, ciRepairStatus: ciRepairStatus) {
                return Resolved(text: caption, timestamp: nil)
            }
        }
        guard column == .doing || (column == .review && isQueued(task: task, runtime: runtime)) else { return nil }

        // Human-driven rows occupy Doing without a worker — never paint
        // them as "Waiting for a slot" / stalled agent work.
        if task.humanDriven && task.status == "active" {
            return Resolved(text: "Human-driven — waiting on you", timestamp: nil)
        }

        let isResolvingConflicts = task.status == "blocked"
            && task.blockedReason == "merge_conflict"
        let isRemediatingCI = task.status == "blocked"
            && task.blockedReason == "ci_failure"
        let isAIReviewing = task.aiReviewing && task.status == "active"

        if runtime?.executionStatus == "claimed" {
            return queuedResult(runtime: runtime, now: now)
        }
        // Transient-recovery banner wins outright — a worker being
        // auto-resumed after a Claude API error looks idle to every
        // other signal, so without this the card would silently show
        // stale/no text instead of "recovering from API error …".
        if let recovering = liveState?.recoveryStatus, !recovering.isEmpty {
            return Resolved(text: recovering, timestamp: nil)
        }
        if !isAIReviewing && isQueued(task: task, runtime: runtime) {
            return isNextUp
                ? nextUpResult(runtime: runtime, now: now)
                : queuedResult(runtime: runtime, now: now,
                               lead: task.status != "todo" && !isPendingExecution(runtime) ? "Waiting" : "Queued")
        }
        // A declared job wait names what the worker is waiting on, so it
        // is shown even for conflict / CI-remediation runs. An expired wait
        // is stalled, not ordinary waiting.
        if let liveState, liveState.activity == .waitOverdue {
            return Resolved(text: AgentActivityState.overdueCaption(liveState), timestamp: nil)
        }
        if let liveState, liveState.isWaitingOnJob {
            let timestamp: ResolvedTimestamp? = {
                guard let expiry = liveState.waitExpiresAt, !expiry.isEmpty else { return nil }
                return ResolvedTimestamp(label: "Until", raw: expiry)
            }()
            return Resolved(text: AgentActivityState.waitCaption(liveState), timestamp: timestamp)
        }
        if liveState?.hungSince != nil {
            return Resolved(text: "Hung — inspect or restart worker", timestamp: nil)
        }
        if isResolvingConflicts { return nil }
        if isRemediatingCI { return nil }
        // A card held for AI review has no worker of its own to describe (a
        // revision's reviewers are bound to the PR's chain root), so say what
        // the engine reports it is waiting on rather than leaving a bare dot.
        if isAIReviewing {
            return liveState == nil
                ? Resolved(text: AgentActivityState.aiReviewCaption(stage: task.aiReviewStage), timestamp: nil)
                : nil
        }
        return liveState?.liveStatus.map { Resolved(text: $0, timestamp: nil) }
    }

}
