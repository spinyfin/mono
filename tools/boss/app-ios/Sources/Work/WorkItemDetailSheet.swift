import BossClientProtocol
import SwiftUI

/// Compact read-only sheet showing `GetWorkItem` details, a Safari PR link,
/// and a one-tap "Ask Coordinator" shortcut. Ready items with a readable
/// review guide lead with that guide under a compact header.
struct WorkItemDetailSheet: View {
    let card: Boss_Client_V1_NavigatorCard
    let board: WorkBoardViewModel
    let onAskCoordinator: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var workItem: Boss_Client_V1_WorkItem?
    @State private var isLoading = true
    @State private var errorMessage: String?
    @State private var hasCapability = false
    @State private var screenshotCapability = false
    @State private var screenshots: [WorkScreenshot]?
    @State private var currentRevisionSeq: Int?
    @State private var screenshotsError: String?
    @State private var screenshotViewer: ScreenshotViewerPresentation?
    @State private var hasOwnerQuestionsCapability = false
    @State private var guideLoader: ReviewGuideLoader
    @State private var mergeController: MergeWhenReadyController
    @State private var secondaryGuideExpanded = false
    @State private var captureScrollTarget: String?
    @State private var seenQuestions: [String: String] = [:]
    @State private var resolvedQuestions: [(id: String, title: String)] = []
    @State private var refreshingQuestions = false

    init(
        card: Boss_Client_V1_NavigatorCard,
        board: WorkBoardViewModel,
        onAskCoordinator: @escaping (String) -> Void
    ) {
        self.card = card
        self.board = board
        self.onAskCoordinator = onAskCoordinator
        _guideLoader = State(initialValue: ReviewGuideLoader(board: board, workItemID: card.rootID))
        _mergeController = State(initialValue: MergeWhenReadyController(card: card, board: board))
    }

    var body: some View {
        NavigationStack {
            ScrollViewReader { proxy in
                List {
                    if ownerQuestionsVisible && (!displayedOwnerQuestions.isEmpty || !displayedResolvedTitles.isEmpty) {
                        OwnerQuestionsSectionsView(
                            questions: displayedOwnerQuestions,
                            resolvedTitles: displayedResolvedTitles
                        )
                    }
                    if isLoading && workItem == nil && displayCard.section == .ready {
                        compactHeaderSection
                        Section {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text("Loading…")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                            }
                            .padding(.vertical, 4)
                        }
                    } else if leadsWithGuide {
                        compactHeaderSection
                        mergeDetailSection
                        screenshotsSection
                        if WorkPresentation.isGuideWriting(summary) {
                            generatingSection
                        }
                        guideSection
                        collapsedBriefSection
                    } else {
                        headerSection
                        mergeDetailSection
                        statusSection
                        if !displayActivities.isEmpty {
                            activitiesSection
                        }
                        if WorkPresentation.isGuideWriting(summary) {
                            generatingSection
                        }
                        if WorkPresentation.isGuideFailedWithoutVersion(summary) {
                            failedSection
                        }
                        screenshotsSection
                        briefSection
                        if offersSecondaryGuide {
                            secondaryGuideSection
                        }
                    }
                    actionsSection
                }
#if os(iOS)
                .listStyle(.insetGrouped)
#endif
                .onChange(of: captureScrollTarget) { _, target in
                    guard let target else { return }
                    proxy.scrollTo(target, anchor: target == "work-detail-actions" ? .bottom : .center)
                }
                .onScrollGeometryChange(for: CGSize.self) { geometry in
                    geometry.contentSize
                } action: { _, _ in
                    // Expanded markdown can finish layout after the first scroll.
                    guard let target = captureScrollTarget else { return }
                    proxy.scrollTo(target, anchor: target == "work-detail-actions" ? .bottom : .center)
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if case let .visible(viewState) = mergeController.presentation {
                    MergeWhenReadyBottomBarView(viewState: viewState) {
                        mergeController.requestConfirmation()
                    }
                }
            }
            .navigationTitle(navigationTitle)
#if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
#endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .confirmationDialog(
                mergeController.confirmationTitle,
                isPresented: $mergeController.isShowingConfirmation,
                titleVisibility: .visible,
                presenting: mergeController.pendingConfirmation
            ) { confirmation in
                Button("Merge When Ready") {
                    Task { await mergeController.confirmMerge(confirmation) }
                }
                Button("Cancel", role: .cancel) {
                    mergeController.cancelConfirmation()
                }
            } message: { confirmation in
                Text(confirmation.message)
            }
        }
        .onChange(of: board.liveCard(rootID: card.rootID)) { _, _ in
            mergeController.observeStreamState()
        }
        .onChange(of: board.ownerQuestionsSignature(rootID: card.rootID)) { _, _ in
            observeOwnerQuestionsUpdate()
        }
        .onChange(of: board.hasOwnerQuestions) { _, enabled in
            hasOwnerQuestionsCapability = enabled
            if !enabled {
                seenQuestions = [:]
                resolvedQuestions = []
            }
        }
        .onChange(of: board.status) { _, _ in
            mergeController.observeStreamState()
        }
        .onChange(of: mergeController.closeRequest) { _, request in
            guard let request,
                request.presentationID == mergeController.presentationID,
                request.rootID == card.rootID
            else { return }
#if os(iOS)
            UINotificationFeedbackGenerator().notificationOccurred(.success)
            UIAccessibility.post(notification: .announcement, argument: NSAttributedString(
                string: request.announcement,
                attributes: [.accessibilitySpeechQueueAnnouncement: true]
            ))
#endif
            dismiss()
        }
        .onDisappear {
            mergeController.invalidatePresentation()
        }
        .task(id: card.rootID) {
            await load()
        }
        .screenshotViewer(
            item: $screenshotViewer,
            currentRevisionSeq: currentRevisionSeq,
            screenshots: screenshots ?? [],
            board: board
        )
    }

    private var ownerQuestionsVisible: Bool {
        hasOwnerQuestionsCapability && board.hasOwnerQuestions
    }

    private var displayedOwnerQuestions: [Boss_Client_V1_OwnerQuestion] {
        guard ownerQuestionsVisible else { return [] }
        return workItem?.ownerQuestions ?? []
    }

    private var displayedResolvedTitles: [String] {
        guard ownerQuestionsVisible else { return [] }
        return resolvedQuestions.map(\.title)
    }

    private var displayCard: Boss_Client_V1_NavigatorCard {
        if let live = board.liveCard(rootID: card.rootID) {
            return live
        }
        if let liveItem = mergeController.loadedWorkItem ?? workItem, liveItem.hasCard {
            return liveItem.card
        }
        return card
    }

    @ViewBuilder private var mergeDetailSection: some View {
        if case let .visible(viewState) = mergeController.presentation {
            MergeWhenReadyDetailSectionView(viewState: viewState)
        }
    }

    private var displayTitle: String {
        if let workItem, !workItem.title.isEmpty { return workItem.title }
        return card.title.isEmpty ? "Untitled" : card.title
    }

    private var displayShortID: UInt64? {
        if let workItem, workItem.hasShortID { return workItem.shortID }
        return displayCard.hasShortID ? displayCard.shortID : nil
    }

    private var displayActivities: [Boss_Client_V1_NavigatorActivity] {
        displayCard.activities
    }

    private var summary: Boss_Client_V1_ReviewGuideSummary? {
        WorkPresentation.reviewGuideSummary(from: workItem)
    }

    /// The guide leads only while the engine still serves one: if the load
    /// succeeded with no guide, the brief layout takes over.
    private var leadsWithGuide: Bool {
        !guideLoader.loadedWithoutGuide
            && WorkPresentation.detailLead(
                section: displayCard.section,
                hasCapability: hasCapability,
                summary: summary
            ) == .reviewGuide
    }

    private var offersSecondaryGuide: Bool {
        !leadsWithGuide
            && WorkPresentation.hasReadableGuide(summary)
            && hasCapability
    }

    private var navigationTitle: String {
        WorkPresentation.shortIDLabel(displayShortID) ?? "Work item"
    }

    private var headerSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 6) {
                if let shortID = WorkPresentation.shortIDLabel(displayShortID) {
                    Text(shortID)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                Text(displayTitle)
                    .font(.title3.weight(.semibold))
                    .textSelection(.enabled)
                if !displayCard.reasonLabel.isEmpty {
                    Text(displayCard.reasonLabel)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            }
            .padding(.vertical, 4)
        }
    }

    private var compactHeaderSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 8) {
                if let shortID = WorkPresentation.shortIDLabel(displayShortID) {
                    Text(shortID)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                Text(displayTitle)
                    .font(.title3.weight(.semibold))
                    .textSelection(.enabled)
                compactBadgeRow
                if let prURL = WorkPresentation.safeWebURL(displayCard.prURL) {
                    Link(destination: prURL) {
                        HStack {
                            Label(WorkPresentation.prLinkLabel(displayCard.prURL), systemImage: "safari")
                            Spacer()
                            Image(systemName: "arrow.up.right")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
            .padding(.vertical, 4)
        }
    }

    @ViewBuilder private var compactBadgeRow: some View {
        let ci = WorkPresentation.ciBadge(displayCard.ciStatus)
        let merge = WorkPresentation.mergeBadge(
            displayCard.mergeReadiness,
            tone: displayCard.mergeReadinessTone
        )
        if ci != nil || merge != nil {
            HStack(spacing: 8) {
                if let ci { StatusBadgeView(badge: ci) }
                if let merge { StatusBadgeView(badge: merge) }
                Spacer(minLength: 0)
            }
        }
    }

    private var statusSection: some View {
        Section("Status") {
            if let section = WorkPresentation.sectionLabel(displayCard.section) {
                labeledRow("Section", section)
            }
            if let status = workItem?.status, !status.isEmpty {
                labeledRow("Item status", status)
            }
            if let ciBadge = WorkPresentation.ciBadge(displayCard.ciStatus) {
                HStack {
                    Text("CI")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    StatusBadgeView(badge: ciBadge, forceLabel: true)
                }
            }
            if let mergeBadge = WorkPresentation.mergeBadge(
                displayCard.mergeReadiness,
                tone: displayCard.mergeReadinessTone
            ) {
                HStack {
                    Text("Merge readiness")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    Spacer()
                    StatusBadgeView(badge: mergeBadge, forceLabel: true)
                }
            }
            if let prURL = WorkPresentation.safeWebURL(displayCard.prURL) {
                Link(destination: prURL) {
                    HStack {
                        Label(WorkPresentation.prLinkLabel(displayCard.prURL), systemImage: "safari")
                        Spacer()
                        Image(systemName: "arrow.up.right")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private var activitiesSection: some View {
        Section("Activity") {
            ForEach(displayActivities, id: \.executionID) { activity in
                HStack(alignment: .firstTextBaseline) {
                    Text(activity.label.isEmpty ? "Active" : activity.label)
                        .font(.subheadline)
                    Spacer()
                    ElapsedTimelineView(startedAtMs: activity.startedAtMs) { elapsed in
                        if let elapsed {
                            Text(elapsed)
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder private var screenshotsSection: some View {
        if screenshotCapability, workItem?.screenshotsAvailable == true {
            if let screenshots {
                if !screenshots.isEmpty {
                    WorkScreenshotsSection(
                        currentRevisionSeq: currentRevisionSeq,
                        screenshots: screenshots,
                        board: board
                    ) { index in
                        screenshotViewer = ScreenshotViewerPresentation(startIndex: index)
                    }
                }
            } else if let screenshotsError {
                Section("Screenshots") {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(screenshotsError)
                            .font(.subheadline)
                            .foregroundStyle(.red)
                        Button("Retry") {
                            Task { await loadScreenshots() }
                        }
                    }
                    .padding(.vertical, 4)
                }
            } else {
                Section("Screenshots") {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Loading screenshots…")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 4)
                }
            }
        }
    }

    private var briefSection: some View {
        Section("Brief") {
            briefContent
        }
    }

    private var collapsedBriefSection: some View {
        Section {
            DisclosureGroup("Brief") {
                briefContent
            }
        }
        .id("work-detail-brief")
    }

    @ViewBuilder private var briefContent: some View {
        if isLoading && workItem == nil {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Loading brief…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .padding(.vertical, 4)
        } else if let errorMessage, workItem == nil {
            VStack(alignment: .leading, spacing: 8) {
                Text(errorMessage)
                    .font(.subheadline)
                    .foregroundStyle(.red)
                Button("Retry") {
                    Task { await load() }
                }
            }
            .padding(.vertical, 4)
        } else if let markdown = workItem?.descriptionMarkdown,
            !markdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            ChatMarkdownText(text: markdown)
                .padding(.vertical, 4)
        } else {
            Text("No brief provided.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }

    private var generatingSection: some View {
        Section {
            Text("A review guide is being written.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }

    private var failedSection: some View {
        Section {
            Text("The review guide could not be generated.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }

    private var guideSection: some View {
        Section("Review guide") {
            guideBody
        }
    }

    private var secondaryGuideSection: some View {
        Section {
            DisclosureGroup("Review guide", isExpanded: $secondaryGuideExpanded) {
                guideBody
            }
            .onChange(of: secondaryGuideExpanded) { _, expanded in
                guard expanded else { return }
                Task { await guideLoader.load() }
            }
        }
    }

    @ViewBuilder private var guideBody: some View {
        if guideLoader.isLoading && guideLoader.guide == nil {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Loading review guide…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .padding(.vertical, 4)
        } else if let guideError = guideLoader.errorMessage, guideLoader.guide == nil {
            VStack(alignment: .leading, spacing: 8) {
                Text(guideError)
                    .font(.subheadline)
                    .foregroundStyle(.red)
                Button("Retry") {
                    Task { await guideLoader.load() }
                }
            }
            .padding(.vertical, 4)
        } else if let guide = guideLoader.guide {
            if !guide.current {
                Label("This guide describes an earlier version of the pull request.", systemImage: "clock")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 2)
            }
            if let findings = guideLoader.findings, !findings.statusText.isEmpty {
                Text(findings.statusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ChatMarkdownText(
                text: displayedGuideMarkdown(guide, findings: guideLoader.findings),
                replaceUnservedImages: true)
                .padding(.vertical, 4)
                .id("work-detail-guide-text")
        }
    }

    private func displayedGuideMarkdown(
        _ guide: Boss_Client_V1_ReviewGuide,
        findings: Boss_Client_V1_ReviewGuideFindings?
    ) -> String {
        var parts = [guide.markdown]
        if let findings, !findings.addendumMarkdown.isEmpty {
            parts.append("### AI review findings")
            parts.append(findings.addendumMarkdown)
        }
        return parts.joined(separator: "\n\n")
    }

    private var actionsSection: some View {
        Section {
            Button {
                let prompt = WorkPresentation.askCoordinatorPrompt(
                    title: displayTitle,
                    shortID: displayShortID,
                    workItemID: workItem?.workItemID ?? card.rootID,
                    prURL: displayCard.prURL
                )
                onAskCoordinator(prompt)
            } label: {
                Label("Ask Coordinator", systemImage: "bubble.left.and.text.bubble.right.fill")
                    .font(.body.weight(.medium))
                    .frame(maxWidth: .infinity, alignment: .center)
            }
        }
        .id("work-detail-actions")
    }

    private func labeledRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label)
                .font(.subheadline)
                .foregroundStyle(.secondary)
            Spacer()
            Text(value)
                .font(.subheadline)
                .textSelection(.enabled)
        }
    }

    private func loadScreenshots() async {
        screenshotsError = nil
        do {
            let list = try await board.loadWorkItemScreenshots(workItemID: card.rootID)
            let ordered = WorkScreenshotOrdering.arrange(list.screenshots)
            currentRevisionSeq = list.currentRevisionSeq
            screenshots = ordered
            if captureFlags.presentScreenshotViewer, !ordered.isEmpty {
                screenshotViewer = ScreenshotViewerPresentation(startIndex: 0)
            }
        } catch {
            screenshots = nil
            currentRevisionSeq = nil
            screenshotsError = WorkPresentation.describe(error)
        }
    }

    private func load() async {
        isLoading = true
        errorMessage = nil
        let mergeCapable = await board.hasMergeWhenReadyCapability()
        hasOwnerQuestionsCapability = await board.hasOwnerQuestionsCapability()
        mergeController.applyLoaded(workItem: workItem, hasCapability: mergeCapable)
        mergeController.observeStreamState()
        do {
            let fetched = try await board.loadWorkItem(workItemID: card.rootID)
            workItem = fetched
            reconcileOwnerQuestions(with: fetched.ownerQuestions)
            hasCapability = await board.hasReviewGuideCapability()
            screenshotCapability = await board.hasWorkItemScreenshotsCapability()
            hasOwnerQuestionsCapability = await board.hasOwnerQuestionsCapability()
            mergeController.applyLoaded(workItem: fetched, hasCapability: mergeCapable)
            let shouldLoadScreenshots = fetched.screenshotsAvailable && screenshotCapability
            let shouldLoadGuide = WorkPresentation.guideFetchMoment(
                section: displayCard.section,
                hasCapability: hasCapability,
                summary: summary
            ) == .onAppear
            if !shouldLoadScreenshots {
                screenshots = []
                currentRevisionSeq = nil
            }
            // Fetch the optional screenshot strip and the review guide concurrently
            // so a slow screenshot list never delays the main guide content.
            async let screenshotsTask: Void = {
                if shouldLoadScreenshots { await loadScreenshots() }
            }()
            async let guideTask: Void = {
                if shouldLoadGuide { await guideLoader.load() }
            }()
            _ = await (screenshotsTask, guideTask)
        } catch {
            errorMessage = WorkPresentation.describe(error)
        }
        isLoading = false
        if captureFlags.presentMergeConfirmation {
            try? await Task.sleep(for: .milliseconds(150))
            mergeController.requestConfirmation()
        }
        if captureFlags.triggerMergeSubmission {
            mergeController.requestConfirmation()
            if let pending = mergeController.pendingConfirmation {
                mergeController.isShowingConfirmation = false
                Task { await mergeController.confirmMerge(pending) }
            }
        }
        if captureFlags.initialScrollPosition != nil, offersSecondaryGuide {
            secondaryGuideExpanded = true
            await guideLoader.load()
        }
        switch captureFlags.initialScrollPosition {
        case .middle:
            try? await Task.sleep(for: .milliseconds(150))
            captureScrollTarget = "work-detail-guide-text"
        case .end:
            try? await Task.sleep(for: .milliseconds(150))
            captureScrollTarget = "work-detail-actions"
        case nil:
            break
        }
    }

    private func observeOwnerQuestionsUpdate() {
        guard ownerQuestionsVisible, !refreshingQuestions else { return }
        refreshingQuestions = true
        Task {
            defer { refreshingQuestions = false }
            if let fetched = try? await board.loadWorkItem(workItemID: card.rootID) {
                workItem = fetched
                reconcileOwnerQuestions(with: fetched.ownerQuestions)
            }
        }
    }

    private func reconcileOwnerQuestions(with current: [Boss_Client_V1_OwnerQuestion]) {
        guard ownerQuestionsVisible else {
            seenQuestions = [:]
            resolvedQuestions = []
            return
        }
        let currentIDs = Set(current.map(\.questionID))
        var stillSeen: [String: String] = [:]
        for (id, title) in seenQuestions {
            if currentIDs.contains(id) {
                stillSeen[id] = title
            } else if !resolvedQuestions.contains(where: { $0.id == id }) {
                resolvedQuestions.append((id: id, title: title))
            }
        }
        for question in current {
            stillSeen[question.questionID] = question.text
            resolvedQuestions.removeAll { $0.id == question.questionID }
        }
        seenQuestions = stillSeen
    }
}
