import AppKit
import SwiftUI

extension WorkCardStatus.Tone {
    var color: Color {
        switch self {
        case .good: .green
        case .progress: .blue
        case .pending: .orange
        case .attention: .red
        case .neutral: .secondary
        }
    }
}

/// Status is always in CI / AI review / merge / worker / revision order.
/// Attention-state workers re-check engine liveness when their details open.
struct WorkBoardCardStatusRow: View, @MainActor Equatable {
    enum Style: Equatable {
        case regular
        case compact
    }

    let statuses: [WorkCardStatus]
    var style: Style = .regular
    var trailingSpacer: Bool = true
    var onRequestMerge: (() -> Void)? = nil
    var repairReviewActions: MergeRepairReviewActions? = nil
    var onCheckWorker: ((WorkCardStatus) -> Void)? = nil
    var onFocusAgent: ((String) -> Void)? = nil
    var onRevealFindings: (() -> Void)? = nil
    var onRevealRevision: (() -> Void)? = nil
    var onRevealWaitBlocker: ((WaitBlockerRef) -> Void)? = nil
    var onRevisionHover: ((Bool) -> Void)? = nil
    /// Grant one extra CI-fix attempt from the exhausted popover.
    var onGrantCiFixAttempt: ((String) -> Void)? = nil
    /// Start an explicit AI review for a PR from the cycle-limit/unreviewed popover.
    var onStartAIReview: ((WorkCardStatus.StartAIReviewTarget) -> Void)? = nil
    /// The steps the merge popover can offer on this card.
    var mergeActions = WorkMergeActionHandlers()
    /// Optional counter for tooltip-bearing button body evaluations.
    var didEvaluateStatus: ((WorkCardStatus.Kind) -> Void)? = nil
    @State private var presented: WorkCardStatus.Kind?

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.statuses == rhs.statuses
            && lhs.style == rhs.style
            && lhs.trailingSpacer == rhs.trailingSpacer
            && (lhs.onRequestMerge != nil) == (rhs.onRequestMerge != nil)
            && lhs.repairReviewActions?.workItemID == rhs.repairReviewActions?.workItemID
    }

    var body: some View {
        HStack(spacing: style == .compact ? 4 : 12) {
            ForEach(statuses) { status in
                if status.isAbsent {
                    // Holds the position so the other icons never move.
                    Color.clear
                        .frame(width: style == .compact ? 16 : 24, height: style == .compact ? 16 : 18)
                        .accessibilityHidden(true)
                } else {
                    WorkBoardCardStatusButton(
                        status: status, style: style, onRequestMerge: onRequestMerge, repairReviewActions: repairReviewActions, isPresented: presented == status.id, presented: $presented,
                        onCheckWorker: onCheckWorker, onFocusAgent: onFocusAgent, onRevealFindings: onRevealFindings,
                        onRevealRevision: onRevealRevision, onRevealWaitBlocker: onRevealWaitBlocker,
                        onRevisionHover: onRevisionHover,
                        onGrantCiFixAttempt: onGrantCiFixAttempt,
                        onStartAIReview: onStartAIReview,
                        mergeActions: mergeActions,
                        didEvaluateStatus: didEvaluateStatus
                    )
                    .equatable()
                }
            }
            if trailingSpacer && style == .regular {
                Spacer(minLength: 0)
            }
        }
    }
}

/// The popover actions every status row wires identically, whether it renders
/// on a kanban card or in the Navigator. One factory so new actions and
/// changed gating reach both surfaces; only select-revision and hover differ.
struct WorkCardPopoverActions {
    let onRequestMerge: (() -> Void)?
    let repairReviewActions: MergeRepairReviewActions?
    let onCheckWorker: (WorkCardStatus) -> Void
    let onFocusAgent: (String) -> Void
    let onRevealFindings: (() -> Void)?
    let onGrantCiFixAttempt: (String) -> Void
    var mergeActions = WorkMergeActionHandlers()

    /// `showsMergeWhenReady` is the caller's effective-column gate (the card
    /// honours optimistic drags; the Navigator uses the task's own column).
    @MainActor
    static func make(
        task: WorkTask, model: ChatViewModel, showsMergeWhenReady: Bool, isRequestingMerge: Bool
    ) -> WorkCardPopoverActions {
        let hasFindings = task.aiReviewState == "reviewed_with_findings"
            || task.aiReviewBadge?.findingsMarkdown != nil
        var actions = WorkCardPopoverActions(
            onRequestMerge: showsMergeWhenReady && !isRequestingMerge
                ? { model.mergeWhenReady(for: task) } : nil,
            repairReviewActions: showsMergeWhenReady && !isRequestingMerge
                ? model.repairReviewActions(for: task) : nil,
            onCheckWorker: { model.recheckWorker($0) },
            onFocusAgent: { model.focusAgentFromWorkCard($0) },
            onRevealFindings: hasFindings
                ? {
                    model.openAIReviewFindings(
                        revisionID: task.aiReviewFindingsRevisionId,
                        findingsMarkdown: task.aiReviewBadge?.findingsMarkdown
                    )
                }
                : nil,
            onGrantCiFixAttempt: { model.grantCiFixAttempt(workItemID: $0) }
        )
        actions.mergeActions = WorkMergeActionHandlers(
            workItemID: task.id,
            startReview: task.prURL.flatMap { url in
                guard let identity = parseGitHubPRURL(url), let number = Int(identity.number) else { return nil }
                return { model.startAIReview(target: .init(workItemID: task.id, prNumber: number, repo: "\(identity.org)/\(identity.repo)")) }
            },
            requestMerge: actions.onRequestMerge,
            requestMergeWithConsent: actions.onRequestMerge == nil
                ? nil
                : { captured in model.mergeWhenReady(for: task, consent: .captured(captured)) },
            designPlanSignoff: task.designPlanSignoff,
            willConfirmMergeRequest: { model.presentInitialMergeConfirmation(for: task.id) },
            readReviewFindings: actions.onRevealFindings,
            unpark: task.hasOwnParkStamp && !task.isParkedViaProject ? { model.unpark(id: task.id) } : nil,
            unparkProject: task.isParkedViaProject ? task.parkedVia.map { via in
                { model.unpark(id: String(via.dropFirst("project:".count))) }
            } : nil,
            resumeDispatch: { model.resumeDispatch() }
        )
        return actions
    }
}

extension WorkBoardCardStatusRow {
    /// Wire the shared kanban status icon row for Navigator surfaces (detail
    /// header and compact row attention icons) using the shared popover actions.
    @MainActor
    static func forNavigator(
        statuses: [WorkCardStatus],
        task: WorkTask,
        model: ChatViewModel,
        style: Style = .regular,
        trailingSpacer: Bool = true,
        isRequestingMerge: Bool = false
    ) -> WorkBoardCardStatusRow {
        let actions = WorkCardPopoverActions.make(
            task: task, model: model,
            showsMergeWhenReady: task.boardColumn == .review && task.isMergeWhenReadyEligible,
            isRequestingMerge: isRequestingMerge
        )
        let revealRevision = {
            let revision = model.mostRecentActiveRevision(forParentID: task.id)
            model.selectWorkCard(task.id)
            model.selectNavigatorRoot(task.id, askID: revision?.id)
            model.navigator.tab = revision != nil ? .activity : .history
        }
        var mergeActions = actions.mergeActions
        mergeActions.openRevision = task.hasInProgressRevision ? revealRevision : nil
        mergeActions.openRunningRevision = statuses.first(where: { $0.id == .merge })?.runningRevisionID.map { revisionID in
            {
                model.selectWorkCard(task.id)
                model.selectNavigatorRoot(task.id, askID: revisionID)
                model.navigator.tab = .activity
            }
        }
        return WorkBoardCardStatusRow(
            statuses: statuses,
            style: style,
            trailingSpacer: trailingSpacer,
            onRequestMerge: actions.onRequestMerge,
            repairReviewActions: actions.repairReviewActions,
            onCheckWorker: actions.onCheckWorker,
            onFocusAgent: actions.onFocusAgent,
            onRevealFindings: actions.onRevealFindings,
            onRevealRevision: revealRevision,
            onRevealWaitBlocker: { blocker in
                if case .unreachable(let reason) = model.revealWorkCard(blocker.workItemID, productID: blocker.productID) {
                    model.workErrorMessage = "Couldn't reveal \(blocker.shortTarget): \(reason)"
                }
            },
            onGrantCiFixAttempt: actions.onGrantCiFixAttempt,
            onStartAIReview: { model.startAIReview(target: $0) },
            mergeActions: mergeActions
        )
    }
}

/// A live worker status changes frequently. Compare each icon separately so
/// rebuilding that status does not rebuild its siblings' native help modifiers.
/// Keep the row's shared popover selection; action closures follow the row's
/// existing equality convention and do not participate in rendering equality.
private struct WorkBoardCardStatusButton: View, @MainActor Equatable {
    let status: WorkCardStatus
    let style: WorkBoardCardStatusRow.Style
    var onRequestMerge: (() -> Void)? = nil
    var repairReviewActions: MergeRepairReviewActions? = nil
    let isPresented: Bool
    @Binding var presented: WorkCardStatus.Kind?
    let onCheckWorker: ((WorkCardStatus) -> Void)?
    let onFocusAgent: ((String) -> Void)?
    let onRevealFindings: (() -> Void)?
    let onRevealRevision: (() -> Void)?
    let onRevealWaitBlocker: ((WaitBlockerRef) -> Void)?
    let onRevisionHover: ((Bool) -> Void)?
    let onGrantCiFixAttempt: ((String) -> Void)?
    let onStartAIReview: ((WorkCardStatus.StartAIReviewTarget) -> Void)?
    let mergeActions: WorkMergeActionHandlers
    let didEvaluateStatus: ((WorkCardStatus.Kind) -> Void)?

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.status == rhs.status
            && lhs.style == rhs.style
            && lhs.isPresented == rhs.isPresented
            && (lhs.onRequestMerge != nil) == (rhs.onRequestMerge != nil)
            && lhs.repairReviewActions?.workItemID == rhs.repairReviewActions?.workItemID
    }

    var body: some View {
        let _ = didEvaluateStatus?(status.id)
        let isCompact = style == .compact
        Button {
            presented = status.id
            if status.id == .worker || status.id == .ci { onCheckWorker?(status) }
        } label: {
            Group {
                if status.tone == .progress {
                    ProgressSymbol(name: status.symbol, size: isCompact ? 11 : 13, color: status.tone.color)
                } else {
                    Image(systemName: status.symbol)
                        .font(.system(size: isCompact ? 11 : 13, weight: .semibold))
                        .foregroundStyle(status.tone.color)
                }
            }
                .overlay(alignment: .topTrailing) {
                    if let badge = status.iconBadgeText {
                        Text(badge).font(.system(size: isCompact ? 7 : 8, weight: .bold))
                            .padding(isCompact ? 1.5 : 2).background(.background, in: Circle())
                            .offset(x: isCompact ? 4 : 5, y: isCompact ? -4 : -5)
                    }
                }
                .frame(width: isCompact ? 16 : 24, height: isCompact ? 16 : 18)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(status.iconLabel)
        .accessibilityLabel(status.iconLabel)
        .accessibilityHint("Show status details")
        .popover(isPresented: Binding(
            get: { isPresented },
            set: { if !$0 { presented = nil } }
        )) {
            WorkCardStatusPopoverContent(
                status: status, onRequestMerge: onRequestMerge.map { action in { presented = nil; action() } },
                repairReviewActions: repairReviewActions,
                onFocusAgent: onFocusAgent.map { action in { runId in presented = nil; action(runId) } },
                onRevealFindings: onRevealFindings.map { action in { presented = nil; action() } },
                onRevealRevision: onRevealRevision.map { action in { presented = nil; action() } },
                onRevealWaitBlocker: onRevealWaitBlocker.map { action in { blocker in presented = nil; action(blocker) } },
                onGrantCiFixAttempt: onGrantCiFixAttempt,
                onStartAIReview: onStartAIReview,
                mergeActions: mergeActions.preceded { presented = nil }
            )
        }
        .onHover { hovering in
            if status.id == .revision && status.tone != .neutral { onRevisionHover?(hovering) }
        }
    }
}

extension WorkCardStatusPopoverContent {
    /// Action for the "Show running revision" control. Uses the engine-named
    /// conflict-fix revision, not the most-recent open descendant.
    static func showRunningRevisionAction(
        status: WorkCardStatus,
        handlers: WorkMergeActionHandlers
    ) -> (() -> Void)? {
        guard status.id == .merge, status.runningRevisionID != nil, status.mergeAction != .openRevision else {
            return nil
        }
        return handlers.openRunningRevision
    }
}

struct WorkCardStatusPopoverContent: View {
    let status: WorkCardStatus
    var onRequestMerge: (() -> Void)? = nil
    var repairReviewActions: MergeRepairReviewActions? = nil
    var detailsExpanded: Bool = false
    var onFocusAgent: ((String) -> Void)? = nil
    var onRevealFindings: (() -> Void)? = nil
    var onRevealRevision: (() -> Void)? = nil
    var onRevealWaitBlocker: ((WaitBlockerRef) -> Void)? = nil
    var onGrantCiFixAttempt: ((String) -> Void)? = nil
    var onStartAIReview: ((WorkCardStatus.StartAIReviewTarget) -> Void)? = nil
    var mergeActions = WorkMergeActionHandlers()
    /// Opens the merge-request confirmation; the capture fixture renders it.
    var confirmingMergeRequest: Bool = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if status.id == .worker, !status.attachedWorkers.isEmpty {
                ForEach(Array(status.attachedWorkers.enumerated()), id: \.element.id) { index, worker in
                    if index > 0 { Divider() }
                    WorkCardWorkerPopoverBlock(
                        worker: worker,
                        tone: worker.needsAttention ? status.tone : .progress,
                        workerCheck: worker.runId == status.workerRunID ? status.workerCheck : nil,
                        onFocusAgent: onFocusAgent
                    )
                }
            } else {
                WorkCardStatusDetail(status: status, detailsExpanded: detailsExpanded, repairReviewActions: repairReviewActions)
            }
            if status.id != .merge, status.mergeAction == nil, let nextStep = status.nextStep {
                Text(nextStep)
                    .font(.caption.weight(.semibold))
                    .fixedSize(horizontal: false, vertical: true)
            }
            if status.requestMerge, status.mergeAction == nil, let onRequestMerge {
                Button("Request merge", action: onRequestMerge)
            }
            if (status.id == .merge || status.mergeAction != nil), WorkCardMergeNextStep.hasContent(status: status, handlers: mergeActions) {
                WorkCardMergeNextStep(
                    status: status, handlers: mergeActions, confirmingMergeRequest: confirmingMergeRequest
                )
            }
            if let showRunning = Self.showRunningRevisionAction(status: status, handlers: mergeActions) {
                Button("Show running revision", action: showRunning)
            }
            if !status.waitBlockers.isEmpty {
                WorkCardWaitBlockersView(blockers: status.waitBlockers, onReveal: onRevealWaitBlocker)
            }
            let waitBlockerURLs = Set(status.waitBlockers.compactMap(\.prURL))
            ForEach(status.blockerLinks.filter { !waitBlockerURLs.contains($0.url.absoluteString) }, id: \.url) { blocker in
                Link(blocker.name, destination: blocker.url)
            }
            if status.checks.isEmpty {
                ForEach(status.builds, id: \.url) { build in
                    Link(build.name, destination: build.url)
                }
            }
            if status.link != nil || status.secondaryLink != nil {
                HStack(spacing: 12) {
                    if let url = status.link {
                        Link(status.linkTitle, destination: url)
                    }
                    if let secondaryURL = status.secondaryLink, let secondaryTitle = status.secondaryLinkTitle {
                        Link(secondaryTitle, destination: secondaryURL)
                    }
                }
            }
            if status.id == .worker, status.attachedWorkers.isEmpty, status.tone != .neutral,
               let onFocusAgent, let runId = status.workerRunID {
                Button("View agent") { onFocusAgent(runId) }
            }
            if status.id == .aiReview, let onRevealFindings {
                Button("Read findings", action: onRevealFindings)
            }
            if status.id == .aiReview, let target = status.startAIReviewTarget {
                if let error = status.startAIReviewError {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if status.startAIReviewPending {
                    Button("Starting review…") {}
                        .disabled(true)
                } else {
                    Button("Start review") {
                        onStartAIReview?(target)
                    }
                }
            }
            if status.id == .revision, status.tone != .neutral, let onRevealRevision {
                Button("Show revisions", action: onRevealRevision)
            }
            if let workItemID = status.grantCiFixWorkItemID {
                if let revisionStatus = status.ciFixRevisionStatus, !revisionStatus.isEmpty {
                    Text(revisionStatus)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let error = status.grantCiFixError {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let reason = status.grantCiFixDisabledReason {
                    Text(reason)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    Button("Try again") {}
                        .disabled(true)
                } else if status.grantCiFixPending {
                    Button("Starting…") {}
                        .disabled(true)
                } else {
                    Button("Try again") {
                        onGrantCiFixAttempt?(workItemID)
                    }
                }
            } else if let revisionStatus = status.ciFixRevisionStatus, !revisionStatus.isEmpty {
                Text(revisionStatus)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(14)
        .frame(width: status.findingDetails.isEmpty ? 320 : 420, alignment: .leading)
    }
}

/// Who moves the merge forward, and the step offered to the person when it is
/// theirs. A merge request is confirmed here, inline, with the same consent
/// the footer control asks for.
struct WorkCardMergeNextStep: View {
    let status: WorkCardStatus
    let handlers: WorkMergeActionHandlers
    @State private var confirmingMergeRequest: Bool
    @State private var mergeClickID = ""
    @State private var capturedDesignPlanSignoff: WorkDesignPlanSignoff? = nil

    init(status: WorkCardStatus, handlers: WorkMergeActionHandlers, confirmingMergeRequest: Bool = false) {
        self.status = status
        self.handlers = handlers
        _confirmingMergeRequest = State(initialValue: confirmingMergeRequest)
        // Capture fixtures mount already-confirming; live clicks set this in
        // `beginMergeConfirmation` so a replaced plan is never shown.
        _capturedDesignPlanSignoff = State(initialValue: confirmingMergeRequest ? handlers.designPlanSignoff : nil)
    }

    /// The button this popover shows: the offered step, when it has a label
    /// and this card can serve it.
    static func offeredButton(
        status: WorkCardStatus, handlers: WorkMergeActionHandlers
    ) -> (action: WorkMergePopoverAction, title: String, handler: () -> Void)? {
        guard let action = status.mergeAction, let title = action.buttonTitle(retryConflictFix: status.retryConflictFix),
              let handler = handlers.handler(for: action) else { return nil }
        let label = action == .startReview && status.startAIReviewPending ? "Starting review…" : title
        return (action, label, handler)
    }

    static func hasContent(status: WorkCardStatus, handlers: WorkMergeActionHandlers) -> Bool {
        status.nextStep?.isEmpty == false || offeredButton(status: status, handlers: handlers) != nil
    }

    private func beginMergeConfirmation(input: String? = nil) {
        mergeClickID = UUID().uuidString
        capturedDesignPlanSignoff = handlers.designPlanSignoff
        record("button_clicked", input.map { ["input": $0] } ?? [:])
        record("confirmation_shown", ["dialog": "merge_when_ready"])
        confirmingMergeRequest = true
        handlers.willConfirmMergeRequest?()
    }

    private func dismissUnansweredConfirmation() {
        guard confirmingMergeRequest else { return }
        confirmingMergeRequest = false
        record("confirmation_dismissed", ["dialog": "merge_when_ready"])
    }

    private func record(_ event: String, _ extra: [String: Any] = [:]) {
        var fields = extra
        fields["click_id"] = mergeClickID
        MergeWhenReadyConsent.record(event, workItemID: handlers.workItemID, surface: "merge_popover", fields)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let nextStep = status.nextStep, !nextStep.isEmpty {
                Text(nextStep)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(status.waitsOnPerson ? .primary : .secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let offered = Self.offeredButton(status: status, handlers: handlers) {
                if offered.action != .requestMerge {
                    Button(offered.title, action: offered.handler)
                        .disabled(offered.action == .startReview && status.startAIReviewPending)
                    if offered.action == .startReview, let error = status.startAIReviewError {
                        Text(error)
                            .font(.caption)
                            .foregroundStyle(.red)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                } else if confirmingMergeRequest {
                    Text(MergeWhenReadyConsent.message(for: capturedDesignPlanSignoff))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 8) {
                        Button(MergeWhenReadyConsent.confirmTitle) {
                            let captured = capturedDesignPlanSignoff
                            record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "confirm"])
                            confirmingMergeRequest = false
                            if let requestMergeWithConsent = handlers.requestMergeWithConsent {
                                requestMergeWithConsent(captured)
                            } else {
                                offered.handler()
                            }
                        }
                        Button("Cancel", role: .cancel) {
                            record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "cancel"])
                            confirmingMergeRequest = false
                        }
                    }
                } else {
                    Button(offered.title) { beginMergeConfirmation() }
                        .accessibilityAction { beginMergeConfirmation(input: "accessibility") }
                }
            }
        }
        .onDisappear { dismissUnansweredConfirmation() }
        .onChange(of: Self.offeredButton(status: status, handlers: handlers)?.action) { _, action in
            if action != .requestMerge { dismissUnansweredConfirmation() }
        }
    }
}

/// Avatar, "Worker: Name" headline, model/liveness/activity lines, and a
/// per-worker View agent button. Used for the one-worker popover and for
/// each attached worker when several are on the card.
struct WorkCardWorkerPopoverBlock: View {
    let worker: WorkCardAttachedWorker
    let tone: WorkCardStatus.Tone
    var workerCheck: LiveWorkerStateStore.CheckState? = nil
    var onFocusAgent: ((String) -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            header
            if workerCheck == .checking {
                HStack { ProgressView().controlSize(.small); Text("Checking…") }
            } else if case .failed(let message) = workerCheck {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            if workerCheck != .checking && !worker.detailText.isEmpty {
                Text([worker.model, worker.activity].compactMap { $0 }.joined(separator: "\n"))
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .help(worker.detailHelpText)
            }
            if let progress = worker.progress, !progress.isEmpty {
                DisclosureGroup("Details") {
                    Text(progress).font(.caption).textSelection(.enabled)
                }
            }
            if let onFocusAgent {
                Button("View agent") { onFocusAgent(worker.runId) }
            }
        }
    }

    private var headerTitle: String {
        workerCheck == .checking ? "Worker" : worker.headline
    }

    @ViewBuilder
    private var header: some View {
        if let persona = worker.persona, let nsImage = TrekIconAssets.portrait(forPersona: persona) {
            HStack(alignment: .center, spacing: 8) {
                Image(nsImage: nsImage)
                    .resizable()
                    .interpolation(.none)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 24, height: 24)
                    .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
                    .accessibilityHidden(true)
                Text(headerTitle)
                    .font(.headline)
                    .foregroundStyle(tone.color)
            }
        } else {
            Label(headerTitle, systemImage: "person.crop.circle.fill")
                .font(.headline)
                .foregroundStyle(tone.color)
        }
    }
}

extension WorkCardStatus.CheckItem {
    var markerSymbol: String {
        switch state {
        case .passed: "checkmark.circle.fill"
        case .failed: "xmark.circle.fill"
        case .pending: "clock"
        }
    }

    var markerColor: Color {
        switch state {
        case .passed: .green
        case .failed: .red
        case .pending: .secondary
        }
    }
}

/// Shared with the isolated capture fixture so it renders the actual popover content.
struct WorkCardStatusDetail: View {
    let status: WorkCardStatus
    var repairReviewActions: MergeRepairReviewActions? = nil
    @State private var showingDetails: Bool

    init(status: WorkCardStatus, detailsExpanded: Bool = false, repairReviewActions: MergeRepairReviewActions? = nil) {
        self.repairReviewActions = repairReviewActions
        self.status = status
        _showingDetails = State(initialValue: detailsExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            popoverHeader
            if status.id == .revision, let nextStep = status.nextStep, !nextStep.isEmpty {
                Text(nextStep)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(status.waitsOnPerson ? .primary : .secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let review = status.repairReview {
                MergeRepairReviewContent(review: review, explanation: status.detail, prURL: status.link, actions: repairReviewActions, detailsExpanded: showingDetails)
            }
            if !status.findingDetails.isEmpty || status.findingSummary?.isEmpty == false {
                DisclosureGroup("Details", isExpanded: $showingDetails) {
                    DisclosureContentScrollView(maxHeight: 320) {
                        VStack(alignment: .leading, spacing: 8) {
                            if let summary = status.findingSummary, !summary.isEmpty {
                                MergeGateFindingText(summary, textStyle: .callout)
                            }
                            ForEach(Array(status.findingDetails.enumerated()), id: \.offset) { _, line in
                                MergeGateFindingText(line, textStyle: .caption)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .padding(.top, 4)
                        .padding(.trailing, 6)
                    }
                }
                .disclosureGroupStyle(.fullRow)
                .font(.caption.weight(.medium))
            }
            if status.workerCheck == .checking {
                HStack { ProgressView().controlSize(.small); Text("Checking…") }
            } else if case .failed(let message) = status.workerCheck {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            if status.prCheck == .checking {
                HStack { ProgressView().controlSize(.small); Text("Refreshing checks…").font(.caption).foregroundStyle(.secondary) }
            } else if case .failed(let message) = status.prCheck {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            let showsDetailText = status.repairReview == nil && !status.detail.isEmpty && status.detail != status.summary
            if !status.checks.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(status.checks) { check in
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: check.markerSymbol)
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(check.markerColor)
                            if let url = check.url {
                                Link(check.name, destination: url)
                                    .font(.caption)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            } else {
                                Text(check.name)
                                    .font(.caption)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            Spacer(minLength: 4)
                            Text(check.statusLabel)
                                .font(.caption)
                                .foregroundStyle(check.state == .failed ? Color.red : Color.secondary)
                        }
                    }
                }
                if let note = status.footerNote, !note.isEmpty {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                }
            } else if status.workerCheck != .checking && showsDetailText {
                if status.id == .merge && status.detail.count > 600 {
                    ScrollView {
                        detailText
                    }
                    .frame(maxHeight: 320)
                } else {
                    detailText
                }
            }
        }
    }

    private var detailText: some View {
        Group {
            if status.retryAt != nil {
                TimelineView(.periodic(from: .now, by: 15)) { context in
                    Text(status.detailCaption(now: context.date))
                }
            } else {
                Text(FriendlyDateProse.engine(status.detail).text)
            }
        }
            .help(status.detailHelpText)
            .font(.caption)
            .foregroundStyle(.primary)
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var headerTitle: String {
        status.workerCheck == .checking ? "Worker" : status.summary
    }

    static func headerAvatar(for status: WorkCardStatus) -> NSImage? {
        guard status.id == .worker, let persona = status.workerPersona else { return nil }
        return TrekIconAssets.portrait(forPersona: persona)
    }

    @ViewBuilder
    private var popoverHeader: some View {
        if let nsImage = Self.headerAvatar(for: status) {
            HStack(alignment: .center, spacing: 8) {
                Image(nsImage: nsImage)
                    .resizable()
                    .interpolation(.none)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 24, height: 24)
                    .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
                    .accessibilityHidden(true)
                Text(headerTitle)
                    .font(.headline)
                    .foregroundStyle(status.tone.color)
            }
        } else {
            Label(headerTitle, systemImage: status.symbol)
                .font(.headline)
                .foregroundStyle(status.tone.color)
        }
    }
}

/// Renders root wait blockers once: title as a link to show that card on the
/// board, status once, and short action labels.
private struct WorkCardWaitBlockersView: View {
    let blockers: [WaitBlockerRef]
    let onReveal: ((WaitBlockerRef) -> Void)?

    private func validURL(for blocker: WaitBlockerRef) -> URL? {
        guard let raw = blocker.prURL, let url = URL(string: raw),
              ["https", "http"].contains(url.scheme?.lowercased() ?? "")
        else { return nil }
        return url
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(blockers.enumerated()), id: \.element.workItemID) { index, blocker in
                if index > 0 { Divider() }
                VStack(alignment: .leading, spacing: 4) {
                    if let onReveal {
                        Button { onReveal(blocker) } label: {
                            Text(blocker.title)
                                .font(.caption)
                                .foregroundStyle(Color.accentColor)
                                .underline()
                                .multilineTextAlignment(.leading)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .buttonStyle(.plain)
                    } else {
                        Text(blocker.title)
                            .font(.caption)
                            .foregroundStyle(.primary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    if let state = blocker.stateLabel, !state.isEmpty {
                        Text(state)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    let prURL = validURL(for: blocker)
                    if blockers.count == 1 {
                        if onReveal != nil || prURL != nil {
                            HStack(spacing: 12) {
                                if let onReveal {
                                    Button("Show that card") { onReveal(blocker) }
                                }
                                if let prURL {
                                    Link("Open \(blocker.prLabel ?? blocker.shortTarget)", destination: prURL)
                                }
                            }
                            .padding(.top, 2)
                        }
                    } else if let prURL {
                        Link("Open \(blocker.prLabel ?? blocker.shortTarget)", destination: prURL)
                            .font(.caption)
                    }
                }
            }
        }
    }
}
