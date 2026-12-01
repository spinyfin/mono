import os
import SwiftUI

/// Click-to-first-content timing for one Navigator brief switch. Begins in the
/// document picker setter and ends when the first chunk (plain or collapsed) of
/// the requested document appears, so Instruments (subsystem `com.boss.app`,
/// category `NavigatorBriefSwitch`) shows the end-to-end delay rather than parse
/// cost. Scoped to the requested document: a first chunk from any other viewer
/// or document never ends the interval, and a superseded request is recorded as
/// cancelled rather than as a success.
@MainActor
final class NavigatorBriefSwitchSignpost {
    private let signposter = OSSignposter(
        subsystem: "com.boss.app", category: "NavigatorBriefSwitch"
    )
    private var pending: (documentID: String, state: OSSignpostIntervalState)?

    func begin(documentID: String) {
        if let pending {
            signposter.emitEvent("briefSwitchCancelled")
            signposter.endInterval("briefSwitch", pending.state)
        }
        pending = (documentID, signposter.beginInterval("briefSwitch"))
    }

    func end(documentID: String) {
        guard let pending, pending.documentID == documentID else { return }
        signposter.endInterval("briefSwitch", pending.state)
        self.pending = nil
    }
}

/// What the preview is a function of: the document and its text. Heading
/// detection is deliberately not part of it, so evaluating the view body never
/// parses markdown.
struct NavigatorBriefPreviewRequest: Equatable {
    let source: String
    let documentID: String
}

/// Owns asynchronous preparation and caching for the Navigator brief preview.
/// Switching documents updates immediately: cache hits render synchronously,
/// while cache misses on a different document clear the previous content into
/// `.loading` immediately. A source change within the same document keeps the
/// previous ready document on screen until the new one is prepared. Completion
/// is guarded by a monotonic request generation counter so rapid back-and-forth
/// switches cannot let a late reply overwrite a newer selection.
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
    private var currentDocumentID: String?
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
        // The pure table-measure and line-start scans run detached, which also
        // yields the click frame so the loading state paints. The CommonMark
        // parse itself is @MainActor and runs in a later main-actor turn.
        let (measure, lineStarts) = await Task.detached(priority: .userInitiated) {
            (
                MarkdownDocumentMeasure.forSource(key.source),
                MarkdownHeadingSections.lineStarts(in: key.source)
            )
        }.value
        // A superseded request must not pay for the main-actor parse.
        if Task.isCancelled {
            return PreparedMarkdownDocument(
                key: key, chunks: [], parsed: [], editorialTopSpacings: [], documentMeasure: 0
            )
        }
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

    /// Fold-by-default headings already resolved per source, so repeat switches
    /// never re-run heading detection.
    private var headingsMemo: [String: Set<String>] = [:]

    /// Like `select(_:documentID:)`, but resolves the fold-by-default headings
    /// off the caller's frame: heading detection is a full CommonMark parse for
    /// documents that mention the fold heading, which must not run in a click
    /// handler before the loading state can paint.
    func select(
        source: String,
        documentID: String?,
        baseURL: URL? = nil,
        resolveHeadings: @escaping @Sendable (String) -> Set<String> = {
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: $0)
        }
    ) {
        // Already showing, loading or resolving this exact request.
        if let state, state.key.source == source, state.key.baseURL == baseURL,
           documentID == currentDocumentID {
            return
        }
        if let known = headingsMemo[source] {
            select(
                PreparedMarkdownKey(source: source, collapsedHeadings: known, baseURL: baseURL),
                documentID: documentID
            )
            return
        }
        loadTask?.cancel()
        generation &+= 1
        let targetGeneration = generation
        let sameDocument = documentID != nil && documentID == currentDocumentID
        currentDocumentID = documentID
        if !(sameDocument && state?.preparedDocument != nil) {
            state = .loading(
                PreparedMarkdownKey(source: source, collapsedHeadings: [], baseURL: baseURL)
            )
        }
        loadTask = Task { [weak self] in
            let headings = await Task.detached(priority: .userInitiated) {
                resolveHeadings(source)
            }.value
            guard let self, !Task.isCancelled, self.generation == targetGeneration else {
                return
            }
            if self.headingsMemo.count >= 32 { self.headingsMemo.removeAll() }
            self.headingsMemo[source] = headings
            // Forced: the placeholder key may equal the resolved key (no
            // fold headings), and heading completion must still consult the
            // cache and start the loader.
            self.prepare(
                PreparedMarkdownKey(source: source, collapsedHeadings: headings, baseURL: baseURL),
                documentID: documentID,
                headingsJustResolved: true
            )
        }
    }

    /// Ensure the preview reflects `key`. Cache hits apply synchronously. A
    /// cache miss for a different document (or an unidentified one) switches to
    /// `.loading(key)` immediately, so stale content never lingers under the new
    /// selection. A cache miss for the same `documentID` keeps the previous
    /// ready document on screen until the new one is prepared. The scans run
    /// detached and the parse in a later main-actor turn, under a fresh
    /// generation number.
    func select(_ key: PreparedMarkdownKey, documentID: String? = nil) {
        prepare(key, documentID: documentID, headingsJustResolved: false)
    }

    private func prepare(
        _ key: PreparedMarkdownKey,
        documentID: String?,
        headingsJustResolved: Bool
    ) {
        if let state, state.key == key, !(headingsJustResolved && state.isLoading) {
            currentDocumentID = documentID
            return
        }
        loadTask?.cancel()
        loadTask = nil
        generation &+= 1
        let targetGeneration = generation
        let sameDocument = documentID != nil && documentID == currentDocumentID
        currentDocumentID = documentID

        if let cached = cache.get(key) {
            state = .ready(cached)
            return
        }

        if !(sameDocument && state?.preparedDocument != nil) {
            state = .loading(key)
        }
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
    /// True while the editor (not the preview) is showing; the preview is not
    /// refreshed per keystroke, only when the user returns to it.
    @State private var editorShown = false
    @State private var signpost = NavigatorBriefSwitchSignpost()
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

    private var previewRequest: NavigatorBriefPreviewRequest {
        NavigatorBriefPreviewRequest(
            source: model.navigatorBriefText(for: document),
            documentID: document.id
        )
    }

    /// The ready document, which may briefly lag the request for a same-document
    /// source change; the viewer renders the prepared document's own source.
    private var preparedForCurrentDocument: PreparedMarkdownDocument? {
        preview.state?.preparedDocument
    }

    /// The single preparation path: heading detection runs off the main actor
    /// inside the controller, never in `body` or a click handler. The preview is
    /// not refreshed while the editor shows (the text is a live draft).
    private func requestPreview(_ request: NavigatorBriefPreviewRequest) {
        preview.select(source: request.source, documentID: request.documentID)
    }

    var body: some View {
        let request = previewRequest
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
                onEditorVisibilityChange: { editorShown = $0 },
                onEdit: { model.beginNavigatorBriefEdit(document) },
                onCancel: { model.cancelNavigatorBriefEdit(document) },
                onSave: { _ = model.saveNavigatorBrief(document) },
                onReload: { model.reloadNavigatorBrief(document) }
            )
        }
        .environment(\.markdownFirstChunkAppear, { [signpost, documentID = request.documentID] in
            signpost.end(documentID: documentID)
        })
        .onAppear {
            if !model.navigatorBriefIsEditing(document.id) {
                requestPreview(request)
            }
        }
        .onChange(of: request) { _, newRequest in
            guard !editorShown else { return }
            requestPreview(newRequest)
        }
        .onChange(of: editorShown) { _, shown in
            if !shown { requestPreview(previewRequest) }
        }
    }

    private var documentPicker: some View {
        HStack(alignment: .center, spacing: 8) {
            Picker("Document", selection: Binding(
                get: { model.navigatorDocument(for: root.id) },
                set: { next in
                    model.setNavigatorDocument(next, rootID: root.id)
                    let nextDoc = model.navigatorDocumentTask(for: root)
                    signpost.begin(documentID: nextDoc.id)
                    requestPreview(NavigatorBriefPreviewRequest(
                        source: model.navigatorBriefText(for: nextDoc),
                        documentID: nextDoc.id
                    ))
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
