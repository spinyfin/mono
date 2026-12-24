import SwiftUI
import Textual

/// Header bar shown above the document body in the async markdown viewer
/// when it is displaying a PR review guide. Reads the live `WorkTask`
/// (not a snapshot captured when the guide opened) so the merge control and
/// currentness banner always reflect the PR's current state — design:
/// "It derives availability from the live root task and the same board
/// eligibility projection, not a snapshot captured when the guide opened."
/// Merge controls share the task eligibility used by kanban and the navigator
/// header, with disabled explanations provided by `WorkItemMergeAction`.
///
/// Deliberately quiet: a guide is "a generated explanation", never an
/// approval. No checkmark, no green success wording, no merge gate tied to
/// guide freshness — a stale/refreshing/failed guide banner is informational
/// only and never disables the merge control below it.
struct ReviewGuideViewerHeader: View {
    let chatModel: ChatViewModel
    @ObservedObject private var drafts: GuideCommentDrafts

    /// `findingsInitiallyExpanded` seeds the addendum disclosure. The
    /// default is collapsed so the generated explanation stays on screen;
    /// the screenshot fixture (`BossReviewGuideCapture`) passes `true` to
    /// photograph the expanded list.
    init(
        chatModel: ChatViewModel,
        rootTaskId: String,
        generatedAt: String?,
        findingsInitiallyExpanded: Bool = false,
        metadataInitiallyExpanded: Bool = false,
        inlineGuide: InlineReviewGuideHeader? = nil,
        isReadOnly: Bool = false,
        isActive: Bool = true
    ) {
        self.chatModel = chatModel
        self.rootTaskId = rootTaskId
        self.generatedAt = generatedAt
        self.inlineGuide = inlineGuide
        self.isReadOnly = isReadOnly
        self.isActive = isActive
        self.drafts = chatModel.commentBridge.draftStore
        _findingsExpanded = State(initialValue: findingsInitiallyExpanded)
        _metadataExpanded = State(initialValue: metadataInitiallyExpanded)
    }
    let rootTaskId: String
    @State private var findingsExpanded: Bool
    /// Inline readers only: the metadata disclosure under the title row.
    @State private var metadataExpanded: Bool
    /// Viewer-local revision composer so "Request revision…" opens directly in
    /// the standalone viewer window without competing with main-window sheets.
    @State private var showingRevisionComposer = false
    /// The open version's generation timestamp (RFC 3339), or `nil` while
    /// still loading.
    let generatedAt: String?
    let inlineGuide: InlineReviewGuideHeader?
    let isActive: Bool
    let isReadOnly: Bool

    var actionsDisabled: Bool { isReadOnly || !chatModel.isConnected }

    /// Plain-words warning when the guide on screen covers an older revision
    /// than the series' current one. Comparison ids are never shown.
    static func staleSourceLabel(comparisonID: String?, selectedID: String?) -> String? {
        guard let comparisonID, let selectedID, selectedID != comparisonID else { return nil }
        return "This guide covers an older source revision."
    }

    private var artifact: CommentArtifactRef? {
        if let inlineGuide { return inlineGuide.artifact }
        if case .loaded(_, _, let artifact) = chatModel.asyncMarkdownViewerVM.state { return artifact }
        return nil
    }

    private func openVersion(_ versionID: String) {
        if let inlineGuide { inlineGuide.openVersion(versionID) }
        else { chatModel.openReviewGuide(versionId: versionID, rootTaskId: rootTaskId, onOpen: false) }
    }

    var body: some View {
        WorkPresentationContent(model: chatModel, read: {
            ReviewHeaderValue(model: chatModel, rootID: rootTaskId, seriesID: displayedSeriesId, inline: inlineGuide != nil)
        }) { _ in content }
        .id([rootTaskId, displayedSeriesId ?? ""])
    }

    @ViewBuilder private var content: some View {
        if let task = chatModel.task(withID: rootTaskId) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .center, spacing: 8) {
                    Text(inlineGuide == nil ? "Review guide \u{2014} generated explanation" : "Review guide")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 8)
                    if inlineGuide == nil || inlineGuide?.versionID != nil {
                        WorkItemMergeAction(
                            model: chatModel, task: task,
                            surface: inlineGuide == nil ? "review_guide_viewer" : "board_inline_guide",
                            origin: inlineGuide == nil ? .reviewGuideViewer : .board,
                            isReadOnly: isReadOnly
                        )
                        .id(task.id)
                    }
                }
                if inlineGuide != nil {
                    DisclosureGroup(isExpanded: $metadataExpanded) {
                        ScrollView { metadata(for: task) }
                            .frame(maxHeight: 180)
                    } label: {
                        Text(compactStatus(for: task))
                            .font(.caption).lineLimit(1)
                            .help([compactStatus(for: task), FriendlyDate.absolute(generatedAt)].compactMap { $0 }.joined(separator: "\n"))
                    }
                    .disclosureGroupStyle(.fullRow)
                } else {
                    metadata(for: task)
                    if let signoff = task.designPlanSignoff {
                        DesignPlanSignoffView(
                            signoff: signoff,
                            compact: true,
                            actionsDisabled: actionsDisabled,
                            onOpenDesignDoc: chatModel.workItemDocPresentation(for: task) != nil
                                ? { chatModel.openWorkItemDoc(task) }
                                : nil,
                            onRequestRevision: !["done", "archived"].contains(task.status)
                                ? { showingRevisionComposer = true }
                                : nil
                        )
                    }
                }
                if inlineGuide == nil { mergeFeedbackRow(for: task) }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 8)
            .background(Color.secondary.opacity(0.06))
            .sheet(isPresented: $showingRevisionComposer) {
                WorkRevisionComposer(
                    taskName: task.name,
                    onSubmit: { description in
                        if chatModel.submitRevision(parentTaskID: task.id, description: description) {
                            showingRevisionComposer = false
                        }
                    },
                    onCancel: { showingRevisionComposer = false }
                )
            }
            .task(id: "\(rootTaskId)|\(displayedSeriesId ?? "")|\(isActive)") {
                // Skip until the guide on screen has a series id, then
                // re-poll immediately when that series changes (same root,
                // replacement PR, or the artifact id arriving after load).
                guard isActive, let seriesId = displayedSeriesId else { return }
                while !Task.isCancelled {
                    chatModel.engine.sendGetReviewGuideSummary(rootTaskId: rootTaskId, seriesId: seriesId)
                    do { try await Task.sleep(for: .seconds(5)) }
                    catch { return }
                }
            }
            Divider()
        }
    }

    func pullRequestLink(for task: WorkTask) -> PRDiffLink? {
        guard let url = task.prURL, let (org, repo, number) = parseGitHubPRURL(url) else { return nil }
        return PRDiffLink(urlString: url, font: .caption, title: "\(org)/\(repo) #\(number)")
    }

    private func metadata(for task: WorkTask) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                if let link = pullRequestLink(for: task) {
                    link
                }
                if let generatedAt {
                    Text("Generated \(AutomationTime.relative(generatedAt, now: Date()))")
                        .help(FriendlyDate.absolute(generatedAt) ?? "Time unavailable")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if let allowance = task.fileCountAllowance {
                Text(allowance.summary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("review-guide-file-count-allowance")
            }
            if let artifact {
                ForEach(drafts.byVersion.keys.sorted(), id: \.self) { versionId in
                    if versionId != artifact.guideVersionId {
                        ForEach(drafts.drafts(for: versionId).filter { $0.seriesId == artifact.id }, id: \.composerId) { draft in
                            Button("Resume draft: " + String(draft.body.prefix(32))) {
                                drafts.pendingResumeVersionId = versionId
                                drafts.pendingResumeComposerId = draft.composerId
                                openVersion(versionId)
                            }
                            .controlSize(.small)
                        }
                    }
                }
            }
            if let seriesId = displayedSeriesId,
               let findings = chatModel.reviewGuideFindingsBySeriesID[seriesId] {
                Text(findings.statusText)
                    .font(.caption)
                    .accessibilityIdentifier("review-guide-findings-status")
                VStack(alignment: .leading, spacing: 4) {
                    FullRowDisclosureHeader(isExpanded: $findingsExpanded) {
                        HStack(spacing: 4) {
                            Text("AI review findings addendum")
                            Spacer(minLength: 0)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(.isHeader)
                    .accessibilityValue(findingsExpanded ? "expanded" : "collapsed")
                    .accessibilityIdentifier("review-guide-findings-toggle")
                    .onHover { hovering in
                        if hovering { NSCursor.pointingHand.push() } else { NSCursor.pop() }
                    }
                    if findingsExpanded {
                        ReviewGuideFindingsAddendumList(markdown: findings.addendumMarkdown)
                    }
                }
                .font(.caption)
            }
            currentnessBanner(for: task)
            ReviewGuideAttachments(chatModel: chatModel, rootTaskId: rootTaskId)
        }
    }

    private func compactStatus(for task: WorkTask) -> String {
        var labels = ["Generated explanation"]
        if let generatedAt { labels.append(AutomationTime.relative(generatedAt, now: Date())) }
        if let comparisonID = inlineGuide?.comparisonID,
           let selected = task.reviewGuideSelectedComparisonId, comparisonID != selected {
            labels.append("Older source revision")
        }
        let currentness = currentness(for: task)
        switch currentness.status {
        case .refreshing: labels.append("Updating explanation…")
        case .refreshFailed: labels.append("Refresh failed")
        case .failed: labels.append("Generation failed")
        case .none: break
        }
        if currentness.showsOpenUpdatedGuide { labels.append("Newer explanation available") }
        if let seriesID = displayedSeriesId, let findings = chatModel.reviewGuideFindingsBySeriesID[seriesID] {
            labels.append(findings.statusText)
        }
        if let allowance = task.fileCountAllowance {
            labels.append(allowance.summary)
        }
        return labels.joined(separator: " · ")
    }

    /// The PR series id of the guide actually on screen, or `nil` while
    /// still loading or if the shared viewer is showing something else
    /// entirely (a design doc, a task description). Findings polling must
    /// scope to this, not to `rootTaskId` alone, so a replacement PR on the
    /// same root cannot swap findings under a still-open older guide.
    private var displayedSeriesId: String? {
        guard artifact?.kind == WireArtifactKind.reviewGuide else { return nil }
        return artifact?.id
    }

    /// Surfaces the same accept/error feedback the board card shows for a
    /// merge action, scoped to this viewer's root task — the merge action
    /// fired from here has otherwise been invisible to a reader who is not
    /// also watching the board window (`mergeFeedbackNotice` renders only on
    /// `WorkBoardCard`, and merge failures land only in `ContentView`'s
    /// modal alert, which is never presented over this separate viewer
    /// window).
    @ViewBuilder
    private func mergeFeedbackRow(for task: WorkTask) -> some View {
        if let notice = chatModel.mergeFeedbackNotice, notice.taskID == task.id {
            WorkMergeFeedbackBanner(message: notice.message) {
                chatModel.clearMergeFeedback()
            }
        } else if let errorMessage = chatModel.mergeErrorNoticesByTaskID[task.id] {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
                EngineText(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.primary)
                Spacer(minLength: 4)
                Button(action: { chatModel.clearMergeError(for: task.id) }) {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                        .font(.caption)
                }
                .buttonStyle(.plain)
                .help("Dismiss")
                .accessibilityLabel("Dismiss merge error")
            }
        }
    }

    private func currentness(for task: WorkTask) -> ReviewGuideViewerCurrentness {
        let taskGuideActive = task.reviewGuideLifecycle == "queued" || task.reviewGuideLifecycle == "generating"
        let requestError = taskGuideActive ? nil : chatModel.reviewGuideRequestErrors[task.id]
        let isRequesting = chatModel.retryingReviewGuideRootTaskIDs.contains(task.id)
        let effectiveLifecycle: String? = isRequesting
            ? "generating"
            : (requestError != nil ? "failed" : task.reviewGuideLifecycle)
        return ReviewGuideViewerCurrentness.from(
            lifecycle: effectiveLifecycle,
            readableVersionId: task.reviewGuideReadableVersionId,
            selectedComparisonId: task.reviewGuideSelectedComparisonId,
            displayedVersionId: inlineGuide != nil ? inlineGuide?.versionID : chatModel.pendingReviewGuideVersionId,
            displayedComparisonId: inlineGuide != nil ? inlineGuide?.comparisonID : chatModel.asyncMarkdownViewerVM.reviewGuideComparisonId,
            error: requestError ?? task.reviewGuideError
        )
    }

    @ViewBuilder
    private func currentnessBanner(for task: WorkTask) -> some View {
        // Derive currentness from the version on screen, not from the
        // series' current readable version. The viewer stays pinned until
        // the user switches, so `task.reviewGuideStaleSource` (computed for
        // the readable pointer) can disagree with what this window shows.
        let currentness = currentness(for: task)
        if let stale = Self.staleSourceLabel(
            comparisonID: inlineGuide != nil ? inlineGuide?.comparisonID : chatModel.asyncMarkdownViewerVM.reviewGuideComparisonId,
            selectedID: task.reviewGuideSelectedComparisonId
        ) {
            Label(stale, systemImage: "clock")
                .font(.caption).foregroundStyle(.secondary)
        }
        if currentness.showsOpenUpdatedGuide {
            HStack(spacing: 8) {
                Text("A newer explanation is available.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button("Open updated guide") {
                    if let versionID = task.reviewGuideReadableVersionId { openVersion(versionID) }
                }
                    .controlSize(.small)
            }
        }
        switch currentness.status {
        case .refreshing:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Updating explanation\u{2026}")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        case .refreshFailed(let displayedStaleSource, let error):
            failedGuideBanner(
                for: task,
                headline: displayedStaleSource
                    ? "Explanation refresh failed \u{2014} this guide covers an older revision."
                    : "Explanation refresh failed.",
                error: error
            )
        case .failed(let error):
            failedGuideBanner(for: task, headline: "Review guide failed to generate.", error: error)
        case .none:
            EmptyView()
        }
    }

    @ViewBuilder
    private func failedGuideBanner(for task: WorkTask, headline: String, error: String?) -> some View {
        let prose = error.map { FriendlyDateProse.engine($0) }
        let summary = ReviewGuideCardPresentation.summaryLine(of: prose?.text)
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle")
                .foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 2) {
                Text(headline)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let summary {
                    Text(summary)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
            Button("Retry") { chatModel.retryOrGenerateReviewGuide(for: task) }
                .controlSize(.small)
                .disabled(actionsDisabled || chatModel.retryingReviewGuideRootTaskIDs.contains(task.id))
        }
        .help([prose?.text ?? headline, prose?.help ?? ""].filter { !$0.isEmpty }.joined(separator: "\n"))
    }
}

/// The expanded addendum list: as tall as its content, scrolling only once
/// that passes `maxHeight`.
///
/// A bare `ScrollView` takes every point its parent offers, so capping it
/// with `.frame(maxHeight:)` alone makes the cap a fixed height. The list
/// instead measures its content and offers the scroll view
/// `min(content, maxHeight)`: short lists fit, long ones scroll. Collapsing
/// or re-expanding recreates this view, so the measurement never carries
/// over from an earlier, larger list.
struct ReviewGuideFindingsAddendumList: View {
    let markdown: String
    /// Longest the list gets before it scrolls.
    static let maxHeight: CGFloat = 200

    var body: some View {
        DisclosureContentScrollView(maxHeight: Self.maxHeight) {
            StructuredText(markdown: markdown)
                .bossMarkdown()
                .textual.textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

/// Display identity and navigation belong to the reader that owns this header.
struct InlineReviewGuideHeader {
    let versionID: String?
    let comparisonID: String?
    let artifact: CommentArtifactRef?
    let openVersion: (String) -> Void
}
