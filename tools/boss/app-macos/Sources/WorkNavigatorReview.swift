import SwiftUI

/// PR review remains available while a revision runs and after it lands.
/// Section membership and the status explanation come from the engine.
struct WorkNavigatorReview: View {
    let context: NavigatorDetailContext
    private let model: ChatViewModel
    @StateObject private var activeState: WorkPresentationValue<Bool>
    @StateObject private var guideState: WorkPresentationValue<NavigatorReviewGuideStore.Reader?>
    @StateObject private var docState: WorkPresentationValue<NavigatorReviewDocValue>
    @State private var selectedSurface: NavigatorReviewSurface = .guide

    init(context: NavigatorDetailContext) {
        self.context = context
        model = context.model
        _activeState = StateObject(wrappedValue: WorkPresentationValue(updates: context.model.presentationUpdates) {
            context.model.navigator.tab == .review
        })
        let store = context.model.navigatorReviewGuides
        let id = context.root.id
        _guideState = StateObject(wrappedValue: WorkPresentationValue(
            initial: store.readers[id], publisher: store.$readers.map { $0[id] }
        ))
        let fallback = context.root
        _docState = StateObject(wrappedValue: WorkPresentationValue(updates: context.model.presentationUpdates) {
            NavigatorReviewDocValue(model: context.model, rootID: id, fallback: fallback)
        })
    }

    static func register(in registry: inout NavigatorDetailRegistry) {
        registry.register(.review) { AnyView(WorkNavigatorReview(context: $0)) }
    }

    private var isActive: Bool { context.isActive ?? activeState.value }
    var actionsDisabled: Bool { context.isReadOnly || !model.isConnected }
    private var root: WorkTask { context.root }
    private var reader: NavigatorReviewGuideStore.Reader? {
        guideState.value.flatMap { $0.prURL == root.prURL ? $0 : nil }
    }
    private var content: ReviewGuideVersionContent? { reader?.content }
    private var artifact: CommentArtifactRef? {
        content.map { .reviewGuide(seriesID: $0.seriesId, versionID: $0.id) }
    }
    private var pane: NavigatorReviewPanePresentation { docState.value.pane }
    private var surface: NavigatorReviewSurface {
        pane.showsSurfacePicker ? selectedSurface : pane.defaultSurface
    }

    var body: some View {
        let _ = NavigatorWorkCounters.shared.record(.reviewBody)
        VStack(alignment: .leading, spacing: 6) {
            actions
            guide
        }
        .environmentObject(model)
        .environment(\.commentBackend, model.commentBridge)
        .environment(\.commentsReadOnly, context.isCommentsReadOnly)
        .environment(\.commentsActive, isActive)
        .environment(\.openOriginalGuide, { versionID in
            model.loadNavigatorReviewGuide(for: root, versionID: versionID)
        })
        .task(id: [root.id, root.prURL ?? "", root.reviewGuideReadableVersionId ?? "", String(isActive)]) {
            guard isActive else {
                model.reviewGuideSurfaceClosed(rootTaskID: root.id)
                return
            }
            // One visit to the tab is one open, however often these inputs change.
            let opened = model.reviewGuideSurfaceOpened(root: root)
            model.loadNavigatorReviewGuide(for: root, onOpen: opened)
        }
        .task(id: "\(root.id)|\(pane.attached?.ref.path ?? "")|\(pane.attached?.ref.gitRef ?? "")|\(isActive)") {
            guard isActive, pane.attached != nil else { return }
            model.loadNavigatorAttachedDoc(for: root)
        }
        .task(id: "\(root.id)|\(isActive)") {
            guard isActive else { return }
            if model.attachmentsByTaskID[root.id] == nil { model.loadAttachments(taskId: root.id) }
        }
        .onDisappear { model.reviewGuideSurfaceClosed(rootTaskID: root.id) }
        .accessibilityIdentifier("navigator-review")
    }

    private var actions: some View {
        HStack(spacing: 8) {
            Image(systemName: "info.circle")
                .help(Self.gateExplanation(root))
                .accessibilityLabel(Self.gateExplanation(root))
            if let url = Self.diffURL(root.prURL) {
                Link("Open PR diff", destination: url)
            }
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) { actionButtons }
                Menu("Review actions") { actionButtons }
            }
        }
    }

    @ViewBuilder
    private var actionButtons: some View {
        if let reader, reader.versions.count > 1 {
            Menu("Guide versions") {
                ForEach(reader.versions, id: \.id) { version in
                    Button("\(FriendlyDate.display(version.generatedAt)) · \(version.id)") {
                        model.loadNavigatorReviewGuide(for: root, versionID: version.id)
                    }
                    .help(FriendlyDate.absolute(version.generatedAt) ?? "")
                }
            }
        }
        if let versionID = reader?.versionID {
            // The visit to this tab was already counted as the open.
            Button("Open guide in window") { model.openReviewGuide(versionId: versionID, rootTaskId: root.id, onOpen: false) }
        }
        if root.boardColumn == .review || root.boardColumn == .done {
            Button("Open review terminal") { model.openReviewTerminal(for: root) }
                .disabled(context.isReadOnly || model.openingReviewTerminalIDs.contains(root.id))
        }
        if let title = root.generateReviewGuideMenuTitle {
            Button(title) { model.generateReviewGuide(for: root) }
                .disabled(actionsDisabled || model.retryingReviewGuideRootTaskIDs.contains(root.id)
                    || ["queued", "generating"].contains(root.reviewGuideLifecycle ?? ""))
        }
    }

    private var guide: some View {
        VStack(spacing: 0) {
            if pane.showsSurfacePicker {
                NativeSegmentedPicker(
                    "Review detail",
                    selection: Binding(get: { surface }, set: { selectedSurface = $0 }),
                    options: [
                        .init(value: .guide, title: "Review guide"),
                        .init(value: .attachedDoc, title: pane.attached?.title ?? "Attached doc"),
                    ]
                )
                .frame(maxWidth: 360)
                .padding(.bottom, 4)
                .accessibilityIdentifier("navigator-review-surface")
            }
            ReviewGuideViewerHeader(
                chatModel: model, rootTaskId: root.id, generatedAt: content?.generatedAt,
                inlineGuide: InlineReviewGuideHeader(
                    versionID: reader?.versionID, comparisonID: content?.comparisonId,
                    artifact: artifact,
                    openVersion: { model.loadNavigatorReviewGuide(for: root, versionID: $0) }
                ),
                isReadOnly: context.isReadOnly, isActive: isActive
            )
            if surface == .attachedDoc {
                attachedDocBody
            } else {
                guideBody
            }
        }
    }

    @ViewBuilder
    private var attachedDocBody: some View {
        switch NavigatorReviewDocBody.from(pane: pane, content: docState.value.content) {
        case .loaded(let markdown, let staleReason, let retryable)?:
            VStack(spacing: 0) {
                if let staleReason {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Image(systemName: "exclamationmark.triangle").foregroundStyle(.orange)
                        Text(staleReason).font(.caption).foregroundStyle(.secondary)
                        Spacer(minLength: 8)
                        if retryable {
                            Button("Retry") { model.loadNavigatorAttachedDoc(for: root, refresh: true) }
                                .controlSize(.small)
                                .disabled(actionsDisabled)
                        }
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 6)
                }
                if let attached = pane.attached {
                    MarkdownDocumentChrome(
                        title: attached.title,
                        subtitle: "\(attached.ref.path) @ \(attached.ref.gitRef)",
                        webURL: attached.webURL,
                        source: markdown,
                        artifact: attached.artifact
                    )
                    .environment(\.markdownCompactHeadings, true)
                    .modifier(RepositoryMarkdownNavigation(ref: attached.ref))
                    .id(attached.ref)
                    .accessibilityIdentifier("navigator-review-attached-doc")
                }
            }
        case .failed(let reason, let retryable, let webURL)?:
            attachedDocMessage(
                title: "Couldn't load the attached document.",
                detail: reason,
                webURL: webURL,
                retry: retryable
            )
        case .broken(let reason, let webURL)?:
            attachedDocMessage(
                title: "The attached document pointer is broken.",
                detail: reason,
                webURL: webURL,
                retry: false
            )
        case .loading(let webURL)?:
            VStack(spacing: 10) {
                ProgressView("Loading attached document…")
                attachedDocGitHubLink(webURL)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityIdentifier("navigator-review-attached-doc-loading")
        case nil:
            EmptyView()
        }
    }

    @ViewBuilder
    private func attachedDocMessage(title: String, detail: String, webURL: String?, retry: Bool) -> some View {
        VStack(spacing: 10) {
            Text(title).foregroundStyle(.secondary)
            Text(detail).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
            attachedDocGitHubLink(webURL)
            if retry {
                Button("Retry loading") { model.loadNavigatorAttachedDoc(for: root, refresh: true) }
                    .disabled(actionsDisabled)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("navigator-review-attached-doc-error")
    }

    @ViewBuilder
    private func attachedDocGitHubLink(_ webURL: String?) -> some View {
        if let webURL, let url = URL(string: webURL) {
            Link("Open the document on GitHub", destination: url)
                .font(.caption)
        }
    }

    @ViewBuilder
    private var guideBody: some View {
        switch reader?.state {
        case .loaded(let content):
            MarkdownDocumentChrome(title: "Review guide", source: content.markdown, artifact: artifact, compact: true)
                .environment(\.markdownCompactHeadings, true)
                .id(content.id)
        case .loading:
            ProgressView("Loading review guide…").frame(maxWidth: .infinity, maxHeight: .infinity)
        case .failed(let message):
            VStack(spacing: 10) {
                Text(message).foregroundStyle(.secondary)
                Button("Retry loading") { model.loadNavigatorReviewGuide(for: root, refresh: true) }
                    .disabled(actionsDisabled)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case nil:
            VStack(spacing: 10) {
                if ["queued", "generating"].contains(root.reviewGuideLifecycle ?? "") {
                    ProgressView("Generating review guide…")
                } else if root.reviewGuideLifecycle != "failed" {
                    Text("No review guide has been generated.").foregroundStyle(.secondary)
                }
                Text("You can review the pull request on GitHub.").font(.caption).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    static func diffURL(_ prURL: String?) -> URL? {
        guard let prURL, let (owner, repo, number) = parseGitHubPRURL(prURL) else {
            return prURL.flatMap(URL.init(string:))
        }
        return URL(string: "https://github.com/\(owner)/\(repo)/pull/\(number)/files")
    }

    static func gateExplanation(_ root: WorkTask) -> String {
        let base: String
        if root.navigator?.root?.mergeEvidence != nil {
            base = "Merged — review guide and evidence are retained for this completed attempt."
        } else {
            let reason = root.navigator?.root?.reasonLabel ?? root.status.replacingOccurrences(of: "_", with: " ")
            if let queue = root.mergeQueueState {
                base = "\(reason) · Merge queue: \(queue). Waiting for the engine to observe the merge."
            } else if root.isMergeWhenReadyEligible {
                base = "\(reason). Merge when ready checks the current PR gates and asks for confirmation if revisions remain open. Guide freshness does not grant approval."
            } else {
                base = "\(reason). Merge is not currently available; the engine updates readiness as work and checks progress."
            }
        }
        if let allowance = root.fileCountAllowance {
            return "\(base) · \(allowance.summary)"
        }
        return base
    }
}

struct NavigatorReviewHistory: View {
    let model: ChatViewModel
    let root: WorkTask
    @StateObject private var guideState: WorkPresentationValue<NavigatorReviewGuideStore.Reader?>

    init(model: ChatViewModel, root: WorkTask) {
        self.model = model
        self.root = root
        let store = model.navigatorReviewGuides
        let id = root.id
        _guideState = StateObject(wrappedValue: WorkPresentationValue(
            initial: store.readers[id], publisher: store.$readers.map { $0[id] }
        ))
    }

    var body: some View {
        if root.prURL != nil {
            VStack(alignment: .leading, spacing: 6) {
                Text("Review guides").font(.headline)
                if let version = root.reviewGuideReadableVersionId {
                    Button("Current readable guide") { open(version) }
                }
                if !viewedVersions.isEmpty {
                    ForEach(viewedVersions, id: \.id) { version in
                        Button("Viewed \(FriendlyDate.display(version.generatedAt)) · \(version.id)") { open(version.id) }
                            .help(FriendlyDate.absolute(version.generatedAt) ?? "")
                    }
                }
            }
        }
    }

    var viewedVersions: [ReviewGuideVersionContent] {
        guard let reader = guideState.value, reader.prURL == root.prURL else { return [] }
        return reader.versions
    }

    func open(_ versionID: String) {
        model.loadNavigatorReviewGuide(for: root, versionID: versionID)
        model.navigator.tab = .review
    }
}
