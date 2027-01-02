import BossClientProtocol
import SwiftUI

/// Compact read-only sheet showing `GetWorkItem` details, a Safari PR link,
/// and a one-tap "Ask Coordinator" shortcut. Ready items with a readable
/// review guide lead with that guide under a compact header; Ready items with
/// a document and no guide lead with the document the same way.
struct WorkItemDetailSheet: View {
    let card: Boss_Client_V1_NavigatorCard
    let board: WorkBoardViewModel
    let onAskCoordinator: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var detailModel: WorkItemDetailOwnerQuestionsModel
    @State private var hasCapability = false
    @State private var screenshotCapability = false
    @State private var screenshots: [WorkScreenshot]?
    @State private var currentRevisionSeq: Int?
    @State private var screenshotsError: String?
    @State private var screenshotViewer: ScreenshotViewerPresentation?
    @State private var hasOwnerQuestionsCapability = false
    @State private var guideLoader: ReviewGuideLoader
    @State private var hasDocumentCapability = false
    @State private var documentLoader: WorkItemDocumentLoader
    @State private var secondaryDocumentExpanded = false
    @State private var mergeController: MergeWhenReadyController
    @State private var answerController: AnswerOwnerQuestionController
    @State private var secondaryGuideExpanded = false
    @State private var captureScrollTarget: String?

    init(
        card: Boss_Client_V1_NavigatorCard,
        board: WorkBoardViewModel,
        onAskCoordinator: @escaping (String) -> Void
    ) {
        self.card = card
        self.board = board
        self.onAskCoordinator = onAskCoordinator
        _detailModel = State(initialValue: WorkItemDetailOwnerQuestionsModel(board: board, rootID: card.rootID))
        _guideLoader = State(initialValue: ReviewGuideLoader(board: board, workItemID: card.rootID))
        _documentLoader = State(initialValue: WorkItemDocumentLoader(board: board, workItemID: card.rootID))
        _mergeController = State(initialValue: MergeWhenReadyController(card: card, board: board))
        _answerController = State(initialValue: AnswerOwnerQuestionController(rootID: card.rootID, board: board))
    }

    private var workItem: Boss_Client_V1_WorkItem? { detailModel.workItem }
    private var isLoading: Bool { detailModel.isLoading }
    private var errorMessage: String? { detailModel.errorMessage }

    var body: some View {
        sheetStack
            .modifier(
                WorkItemDetailLifecycleModifier(
                    rootID: card.rootID,
                    board: board,
                    detailModel: detailModel,
                    mergeController: mergeController,
                    answerController: answerController,
                    hasOwnerQuestionsCapability: $hasOwnerQuestionsCapability,
                    screenshotViewer: $screenshotViewer,
                    currentRevisionSeq: currentRevisionSeq,
                    screenshots: screenshots,
                    onDismiss: { dismiss() },
                    onLoad: { await load() }
                )
            )
            .onChange(of: lead) { _, _ in
                Task { await loadLeadingDocumentIfNeeded() }
            }
    }

    @ViewBuilder
    private var sheetStack: some View {
        NavigationStack {
            scrollContent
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
                .modifier(
                    AnswerOwnerQuestionDialogModifier(
                        controller: answerController,
                        presentCaptureOverlay: captureFlags.presentAnswerConfirmation
                    )
                )
        }
    }

    @ViewBuilder
    private var scrollContent: some View {
        ScrollViewReader { proxy in
            detailList
                .onChange(of: captureScrollTarget) { _, _ in
                    scrollCapture(proxy)
                }
                .onScrollGeometryChange(for: CGSize.self) { geometry in
                    geometry.contentSize
                } action: { _, _ in
                    scrollCapture(proxy)
                }
        }
    }

    @ViewBuilder
    private var detailList: some View {
        List {
            if ownerQuestionsVisible && (!displayedOwnerQuestions.isEmpty || !displayedResolvedTitles.isEmpty) {
                OwnerQuestionsSectionsView(
                    questions: displayedOwnerQuestions,
                    resolvedTitles: displayedResolvedTitles,
                    controller: answerController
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
            } else if lead == .reviewGuide {
                compactHeaderSection
                mergeDetailSection
                designPlanSignoffSection
                screenshotsSection
                if WorkPresentation.isGuideWriting(summary) {
                    generatingSection
                }
                guideSection
                collapsedBriefSection
            } else if lead == .document {
                compactHeaderSection
                mergeDetailSection
                designPlanSignoffSection
                screenshotsSection
                if WorkPresentation.isGuideWriting(summary) {
                    generatingSection
                }
                absenceReasonSection
                documentSection
                collapsedBriefSection
            } else {
                headerSection
                mergeDetailSection
                designPlanSignoffSection
                statusSection
                if !displayActivities.isEmpty {
                    activitiesSection
                }
                if WorkPresentation.isGuideWriting(summary) {
                    generatingSection
                }
                if absenceReason != nil {
                    absenceReasonSection
                } else if WorkPresentation.isGuideFailedWithoutVersion(summary) {
                    failedSection
                }
                screenshotsSection
                briefSection
                if offersSecondaryGuide {
                    secondaryGuideSection
                }
                if offersDocument {
                    secondaryDocumentSection
                }
            }
            actionsSection
        }
#if os(iOS)
        .listStyle(.insetGrouped)
#endif
    }

    private func scrollCapture(_ proxy: ScrollViewProxy) {
        guard let target = captureScrollTarget else { return }
        let anchor: UnitPoint =
            if target == "work-detail-actions" || captureFlags.initialScrollPosition == .planChoices {
                // The first passage at the bottom leaves the answer choices above it in view.
                .bottom
            } else if target.hasPrefix("owner-question-passage-") {
                .top
            } else {
                .center
            }
        proxy.scrollTo(target, anchor: anchor)
    }

    private var ownerQuestionsVisible: Bool {
        hasOwnerQuestionsCapability && board.hasOwnerQuestions
    }

    private var displayedOwnerQuestions: [Boss_Client_V1_OwnerQuestion] {
        detailModel.displayedOwnerQuestions(
            capabilityConfirmed: hasOwnerQuestionsCapability,
            retaining: answerController.closedAttemptQuestions
        )
    }

    private var displayedResolvedTitles: [String] {
        detailModel.displayedResolvedTitles(
            capabilityConfirmed: hasOwnerQuestionsCapability,
            retaining: answerController.closedAttemptQuestions
        )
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
            if mergeController.requiresDetailReload && viewState.button != nil {
                Section {
                    Button("Reload details") { Task { await load() } }
                        .disabled(isLoading)
                }
            }
        }
    }

    private var designPlanSignoff: WorkDesignPlanSignoff? {
        guard let item = mergeController.loadedWorkItem, item.hasDesignPlanSignoff else {
            return nil
        }
        return WorkDesignPlanSignoff(item.designPlanSignoff)
    }

    @ViewBuilder private var designPlanSignoffSection: some View {
        if let designPlanSignoff {
            Section("Plan disclosures") {
                DesignPlanSignoffView(signoff: designPlanSignoff)
            }
            .id("work-detail-plan-disclosures")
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
    /// succeeded with no guide, the document or brief layout takes over.
    private var lead: WorkPresentation.DetailLead {
        WorkPresentation.detailLead(
            section: displayCard.section,
            hasCapability: hasCapability,
            summary: summary,
            guideMissing: guideLoader.loadedWithoutGuide,
            offersDocument: offersDocument
        )
    }

    private var offersDocument: Bool {
        WorkPresentation.offersDocument(hasCapability: hasDocumentCapability, item: workItem)
    }

    private var absenceReason: String? {
        WorkPresentation.guideAbsenceReason(from: workItem)
    }

    private var offersSecondaryGuide: Bool {
        lead != .reviewGuide
            && WorkPresentation.hasReadableGuide(summary)
            && hasCapability
    }

    private var navigationTitle: String {
        WorkPresentation.shortIDLabel(displayShortID) ?? "Work item"
    }

    private var headerSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    if let shortID = WorkPresentation.shortIDLabel(displayShortID) {
                        Text(shortID)
                            .font(.caption.monospacedDigit().weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                    if displayCard.humanDriven {
                        StatusBadgeView(
                            badge: .init(
                                label: "Your task",
                                systemImage: "person.fill",
                                tone: .info
                            ),
                            allowsWrapping: false
                        )
                    }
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
        if WorkPresentation.screenshotLoadDecision(
            hasCapability: screenshotCapability,
            screenshotsAvailable: workItem?.screenshotsAvailable == true
        ) == .load {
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
                Text(WorkPresentation.reviewGuideStatus(findings.statusText))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ChatMarkdownText(
                text: displayedGuideMarkdown(guide, findings: guideLoader.findings),
                replaceUnservedImages: true,
                compactGuideHeadings: true)
                .padding(.vertical, 4)
                .id("work-detail-guide-text")
        }
    }

    @ViewBuilder private var absenceReasonSection: some View {
        if let absenceReason {
            Section {
                Text(absenceReason)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
        }
    }

    private var documentSection: some View {
        Section("Document") {
            documentBody
        }
    }

    private var secondaryDocumentSection: some View {
        Section {
            DisclosureGroup("Document", isExpanded: $secondaryDocumentExpanded) {
                documentBody
            }
            .onChange(of: secondaryDocumentExpanded) { _, expanded in
                guard expanded else { return }
                Task { await documentLoader.load() }
            }
        }
    }

    @ViewBuilder private var documentBody: some View {
        if let markdown = documentLoader.markdown {
            if markdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Text("The document is empty.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            } else {
                ChatMarkdownText(text: markdown, replaceUnservedImages: true, plainTextUnopenableLinks: true)
                    .padding(.vertical, 4)
            }
        } else if let documentError = documentLoader.errorMessage {
            VStack(alignment: .leading, spacing: 8) {
                Text(documentError)
                    .font(.subheadline)
                    .foregroundStyle(.red)
                Button("Retry") {
                    Task { await documentLoader.load() }
                }
            }
            .padding(.vertical, 4)
        } else {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Loading document…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            .padding(.vertical, 4)
        }
    }

    private func loadLeadingDocumentIfNeeded() async {
        await documentLoader.loadIfLeading(lead)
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
            let list = try await board.loadScreenshotsIfAvailable(
                workItemID: card.rootID,
                screenshotsAvailable: workItem?.screenshotsAvailable == true,
                hasCapability: screenshotCapability
            )
            guard let list else {
                screenshots = []
                currentRevisionSeq = nil
                return
            }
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
        let mergeCapable = await board.hasMergeWhenReadyCapability()
        hasOwnerQuestionsCapability = await board.hasOwnerQuestionsCapability()
        answerController.applyCapability(await board.hasAnswerOwnerQuestionsCapability())
        // No head counts as reviewed until this load's content is on screen.
        mergeController.applyLoaded(workItem: nil, hasCapability: mergeCapable)
        mergeController.observeStreamState()
        if let fetched = await detailModel.load() {
            hasCapability = await board.hasReviewGuideCapability()
            screenshotCapability = await board.hasWorkItemScreenshotsCapability()
            hasOwnerQuestionsCapability = await board.hasOwnerQuestionsCapability()
            answerController.applyCapability(await board.hasAnswerOwnerQuestionsCapability())
            hasDocumentCapability = await board.hasWorkItemDocumentCapability()
            let shouldLoadScreenshots = WorkPresentation.screenshotLoadDecision(
                hasCapability: screenshotCapability,
                screenshotsAvailable: fetched.screenshotsAvailable
            ) == .load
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
                // Pin the reviewed head only once the guide and document have
                // loaded, off the screenshot path. The guide load comes first
                // because it can change what leads.
                await mergeController.applyLoaded(
                    workItem: fetched, hasCapability: mergeCapable, after: documentLoader, lead: lead)
            }()
            _ = await (screenshotsTask, guideTask)
        } else {
            // A failed reload keeps the earlier detail on screen, so pin that.
            // `workItem` is the live model and can move to a new head from an
            // owner-question refresh without reloading the guide; pin the item
            // whose content this sheet last loaded.
            await mergeController.applyLoaded(
                workItem: mergeController.lastLoadedWorkItem,
                hasCapability: mergeCapable,
                after: documentLoader,
                lead: lead)
        }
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
        applyAnswerCaptureFlags()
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
        case .screenshots:
            try? await Task.sleep(for: .milliseconds(150))
            captureScrollTarget = "work-screenshots"
        case .planChoices, .planPassages:
            try? await Task.sleep(for: .milliseconds(300))
            captureScrollTarget = OwnerQuestionStuckPlanPassageRow.scrollID(.cause)
        case .planFindings:
            try? await Task.sleep(for: .milliseconds(300))
            captureScrollTarget = OwnerQuestionStuckPlanPassageRow.scrollID(.findings)
        case nil:
            break
        }
    }

    private func applyAnswerCaptureFlags() {
        if captureFlags.perItemComplete,
            let question = displayedOwnerQuestions.first(where: { !$0.choiceItems.isEmpty })
        {
            answerController.applyCaptureSelections(
                questionID: question.questionID,
                complete: true,
                items: question.choiceItems,
                choices: question.choices
            )
        }
        if let phase = captureFlags.answerCapturePhase,
            let question = displayedOwnerQuestions.first
        {
            answerController.applyCapturePhase(phase, questionID: question.questionID)
        }
        if captureFlags.presentAnswerConfirmation,
            let question = displayedOwnerQuestions.first,
            let choice = question.answerChoices.first(where: \.needsConfirmation)
        {
            answerController.choose(question, label: choice.label)
        }
        if captureFlags.triggerAnswerSubmission, let question = displayedOwnerQuestions.first {
            let label = question.answerChoices.first(where: { !$0.needsConfirmation })?.label
                ?? question.answerChoices.first?.label
                ?? OwnerQuestionFormatting.yesNoLabels(for: question).yes
            answerController.choose(question, label: label)
            if let pending = answerController.pendingConfirmation {
                answerController.isShowingConfirmation = false
                Task { await answerController.confirm(pending) }
            }
        }
    }
}

private struct WorkItemDetailLifecycleModifier: ViewModifier {
    let rootID: String
    var board: WorkBoardViewModel
    @Bindable var detailModel: WorkItemDetailOwnerQuestionsModel
    @Bindable var mergeController: MergeWhenReadyController
    @Bindable var answerController: AnswerOwnerQuestionController
    @Binding var hasOwnerQuestionsCapability: Bool
    @Binding var screenshotViewer: ScreenshotViewerPresentation?
    var currentRevisionSeq: Int?
    var screenshots: [WorkScreenshot]?
    var onDismiss: () -> Void
    var onLoad: () async -> Void

    func body(content: Content) -> some View {
        content
            .onChange(of: board.liveCard(rootID: rootID)) { _, _ in
                mergeController.observeStreamState()
            }
            .onChange(of: board.ownerQuestionsSignature(rootID: rootID)) { _, _ in
                detailModel.observeOwnerQuestionsUpdate()
                answerController.observeLiveQuestions(
                    Set(board.liveOwnerQuestions(rootID: rootID).map(\.questionID)),
                    streamCaughtUp: board.isStreamLiveAndCaughtUp
                )
            }
            .onChange(of: board.isStreamLiveAndCaughtUp) { _, caughtUp in
                detailModel.reconcileWithLiveStream()
                if caughtUp {
                    Task { await answerController.reconcileAfterUnknownOutcome() }
                }
            }
            .onChange(of: board.hasOwnerQuestions) { _, enabled in
                hasOwnerQuestionsCapability = enabled
                if !enabled {
                    detailModel.clearOwnerQuestionsState()
                }
            }
            .onChange(of: board.hasAnswerOwnerQuestions) { _, enabled in
                answerController.applyCapability(enabled)
            }
            .onChange(of: board.status) { _, _ in
                mergeController.observeStreamState()
            }
            .onChange(of: mergeController.closeRequest) { _, request in
                handleCloseRequest(request)
            }
            .onDisappear {
                detailModel.cancel()
                mergeController.invalidatePresentation()
            }
            .task(id: rootID) {
                await onLoad()
            }
            .screenshotViewer(
                item: $screenshotViewer,
                currentRevisionSeq: currentRevisionSeq,
                screenshots: screenshots ?? [],
                board: board
            )
    }

    private func handleCloseRequest(_ request: MergeWhenReadyController.CloseRequest?) {
        guard let request,
            request.presentationID == mergeController.presentationID,
            request.rootID == rootID
        else { return }
#if os(iOS)
        UINotificationFeedbackGenerator().notificationOccurred(.success)
        UIAccessibility.post(notification: .announcement, argument: NSAttributedString(
            string: request.announcement,
            attributes: [.accessibilitySpeechQueueAnnouncement: true]
        ))
#endif
        onDismiss()
    }
}

/// Split out of `WorkItemDetailSheet.body` so Swift can type-check the sheet
/// in reasonable time. Overlay paints the same title, effect, and buttons as
/// the dialog: system confirmationDialog chrome is not painted offscreen.
private struct AnswerOwnerQuestionDialogModifier: ViewModifier {
    @Bindable var controller: AnswerOwnerQuestionController
    var presentCaptureOverlay: Bool

    func body(content: Content) -> some View {
        content
            .confirmationDialog(
                controller.pendingConfirmation?.title ?? "Confirm this answer?",
                isPresented: $controller.isShowingConfirmation,
                titleVisibility: .visible,
                presenting: controller.pendingConfirmation
            ) { pending in
                Button("Confirm") {
                    Task { await controller.confirm(pending) }
                }
                Button("Cancel", role: .cancel) {
                    controller.cancelConfirmation()
                }
            } message: { pending in
                Text(pending.message)
            }
            .overlay {
                if presentCaptureOverlay, let pending = controller.pendingConfirmation {
                    captureOverlay(pending)
                }
            }
    }

    @ViewBuilder
    private func captureOverlay(_ pending: AnswerOwnerQuestionController.PendingConfirmation) -> some View {
        ZStack {
            Color.black.opacity(0.35)
                .ignoresSafeArea()
            VStack(alignment: .leading, spacing: 12) {
                Text(pending.title)
                    .font(.headline)
                Text(pending.message)
                    .font(.body)
                    .fixedSize(horizontal: false, vertical: true)
                HStack {
                    Button("Cancel", role: .cancel) {}
                    Spacer()
                    Button("Confirm") {}
                        .buttonStyle(.borderedProminent)
                }
            }
            .padding(20)
            .frame(maxWidth: 320)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14))
        }
    }
}
