import SwiftUI

/// Owns asynchronous preparation and caching for the Navigator brief preview.
/// Switching documents updates immediately: cache hits render synchronously,
/// while cache misses clear the previous content into `.loading` immediately
/// and guard completion with a monotonic request generation counter so rapid
/// back-and-forth switches cannot let a late reply overwrite a newer selection.
@MainActor
final class NavigatorBriefPreviewController: ObservableObject {
    enum State {
        case loading(PreparedMarkdownKey)
        case ready(PreparedMarkdownDocument)

        var key: PreparedMarkdownKey {
            switch self {
            case .loading(let key): return key
            case .ready(let document): return document.key
            }
        }

        var preparedDocument: PreparedMarkdownDocument? {
            if case .ready(let document) = self { return document }
            return nil
        }

        var isLoading: Bool {
            if case .loading = self { return true }
            return false
        }
    }

    typealias Loader = @Sendable (PreparedMarkdownKey) async -> PreparedMarkdownDocument

    @Published private(set) var state: State?
    private(set) var generation: UInt64 = 0
    private var loadTask: Task<Void, Never>?
    private let cache: PreparedMarkdownCache
    private let loader: Loader

    init(
        cache: PreparedMarkdownCache = .shared,
        loader: @escaping Loader = NavigatorBriefPreviewController.defaultLoader
    ) {
        self.cache = cache
        self.loader = loader
    }

    deinit {
        loadTask?.cancel()
    }

    static let defaultLoader: Loader = { key in
        // Compute pure table-measure and line-start scans off the main actor,
        // which also yields the click frame so the loading state paints before
        // Textual's @MainActor parser runs its single pass.
        let (measure, lineStarts) = await Task.detached(priority: .userInitiated) {
            (
                MarkdownDocumentMeasure.forSource(key.source),
                MarkdownHeadingSections.lineStarts(in: key.source)
            )
        }.value
        return await MainActor.run {
            PreparedMarkdownDocument.prepare(
                source: key.source,
                collapsedHeadings: key.collapsedHeadings,
                baseURL: key.baseURL,
                precomputedMeasure: measure,
                precomputedLineStarts: lineStarts
            )
        }
    }

    /// Ensure the preview reflects `key`. Cache hits apply synchronously;
    /// cache misses switch to `.loading(key)` immediately and prepare off the
    /// main actor under a fresh generation number.
    func select(_ key: PreparedMarkdownKey) {
        if let state, state.key == key {
            return
        }
        loadTask?.cancel()
        loadTask = nil
        generation &+= 1
        let targetGeneration = generation

        if let cached = cache.get(key) {
            state = .ready(cached)
            return
        }

        // Clear any previously displayed document immediately so stale content
        // never lingers under the new selection while parsing runs.
        state = .loading(key)
        let loader = self.loader
        loadTask = Task { [weak self] in
            let prepared = await loader(key)
            guard let self, !Task.isCancelled, self.generation == targetGeneration else {
                return
            }
            self.cache.insert(prepared)
            self.state = .ready(prepared)
            self.loadTask = nil
        }
    }
}

/// Original brief vs current ask, with per-document drafts that survive
/// section movement and tab changes.
struct WorkNavigatorBrief: View {
    let context: NavigatorDetailContext
    @StateObject private var preview = NavigatorBriefPreviewController()
    private var model: ChatViewModel { context.model }
    private var root: WorkTask { context.root }
    private var document: WorkTask { model.navigatorDocumentTask(for: root) }
    private var ask: WorkTask? {
        root.navigator?.root?.revisions.currentTaskId.flatMap { model.task(withID: $0) }
    }
    private var historicalAsk: WorkTask? {
        model.navigator.historicalDocumentByRoot[root.id]
            .flatMap { id -> WorkTask? in
                guard id != root.id, id != ask?.id else { return nil }
                return model.task(withID: id)
            }
    }

    private var previewKey: PreparedMarkdownKey {
        let text = model.navigatorBriefText(for: document)
        return PreparedMarkdownKey(
            source: text,
            collapsedHeadings: RevisionBriefCollapsibleHeadings.collapsedByDefault(in: text),
            baseURL: nil
        )
    }

    private var preparedForCurrentDocument: PreparedMarkdownDocument? {
        guard let prepared = preview.state?.preparedDocument, prepared.key == previewKey else {
            return nil
        }
        return prepared
    }

    var body: some View {
        let key = previewKey
        let prepared = preparedForCurrentDocument
        let isLoading = prepared == nil
        VStack(alignment: .leading, spacing: 8) {
            WorkItemBriefEditor(
                documentID: document.id,
                title: documentTitle,
                source: document.description,
                draft: draftBinding,
                isEditing: model.navigatorBriefIsEditing(document.id),
                remoteChanged: model.navigatorBriefChangedRemotely(document),
                readOnly: context.isReadOnly || !model.navigatorBriefCanEdit(document),
                showsAgentNotice: root.navigator?.root?.knownSection == .working,
                headerLeading: hasMultipleDocuments ? AnyView(documentPicker) : nil,
                preparedDocument: prepared,
                isLoadingPreview: isLoading,
                onEdit: { model.beginNavigatorBriefEdit(document) },
                onCancel: { model.cancelNavigatorBriefEdit(document) },
                onSave: { _ = model.saveNavigatorBrief(document) },
                onReload: { model.reloadNavigatorBrief(document) }
            )
        }
        .onAppear {
            preview.select(key)
        }
        .onChange(of: key) { _, newKey in
            preview.select(newKey)
        }
    }

    private var documentPicker: some View {
        HStack(alignment: .center, spacing: 8) {
            Picker("Document", selection: Binding(
                get: { model.navigatorDocument(for: root.id) },
                set: { next in
                    model.setNavigatorDocument(next, rootID: root.id)
                    let nextDoc = model.navigatorDocumentTask(for: root)
                    let nextText = model.navigatorBriefText(for: nextDoc)
                    preview.select(
                        PreparedMarkdownKey(
                            source: nextText,
                            collapsedHeadings: RevisionBriefCollapsibleHeadings.collapsedByDefault(in: nextText),
                            baseURL: nil
                        )
                    )
                }
            )) {
                Text("Original brief").tag(NavigatorBriefDocument.original)
                if let ask, ask.id != root.id {
                    Text("Current ask").tag(NavigatorBriefDocument.currentAsk)
                }
                if historicalAsk != nil || model.navigatorDocument(for: root.id) == .historical {
                    Text("Historical ask").tag(NavigatorBriefDocument.historical)
                }
            }
            .labelsHidden()
            .pickerStyle(.menu)
            .controlSize(.small)
            .fixedSize()
            .accessibilityIdentifier("navigator-brief-document")
            if document.id != root.id {
                askLabel(document)
            }
        }
    }

    /// The document picker only exists when there is something to pick: a
    /// distinct current ask, or a historical ask that is being viewed or remembered.
    var hasMultipleDocuments: Bool {
        Self.hasMultipleDocuments(
            rootID: root.id,
            askID: ask?.id,
            document: model.navigatorDocument(for: root.id),
            historicalID: historicalAsk?.id
        )
    }

    static func hasMultipleDocuments(
        rootID: String,
        askID: String?,
        document: NavigatorBriefDocument,
        historicalID: String? = nil
    ) -> Bool {
        (askID != nil && askID != rootID)
            || document == .historical
            || (historicalID != nil && historicalID != rootID && historicalID != askID)
    }

    private var draftBinding: Binding<String> {
        Binding(
            get: { model.navigatorBriefText(for: document) },
            set: { text in
                if !model.navigatorBriefIsEditing(document.id) {
                    model.beginNavigatorBriefEdit(document)
                }
                model.setNavigatorBriefText(document.id, text: text)
            }
        )
    }

    /// Title of the resolved document, never the stored choice: a choice
    /// that no longer resolves has already fallen back to the root.
    var documentTitle: String {
        switch model.navigatorDocument(for: root.id) {
        case .original: return "Original brief"
        case .currentAsk: return "Current ask"
        case .historical: return "Historical ask"
        }
    }

    /// Engine-owned revision number and source, as the Kanban header shows.
    static func revisionBadgeInputs(_ ask: WorkTask) -> (seq: Int?, origin: EngineRevisionOrigin?) {
        (ask.revisionSeq, EngineRevisionOrigin(createdVia: ask.createdVia))
    }

    private func askLabel(_ ask: WorkTask) -> some View {
        let inputs = Self.revisionBadgeInputs(ask)
        return HStack(alignment: .center, spacing: 6) {
            if let seq = inputs.seq {
                RevisionBadge(seq: seq)
                    .fixedSize()
            }
            if let origin = inputs.origin {
                EngineRevisionBadge(origin: origin)
                    .fixedSize()
            }
            Text(ask.name)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .accessibilityIdentifier("navigator-brief-ask-label")
    }
}
