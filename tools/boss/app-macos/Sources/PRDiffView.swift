import Combine
import SwiftUI
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
#endif

/// Shared by the navigator tab and the value-keyed PR window.
struct PRDiffView: View {
    let model: ChatViewModel
    @StateObject private var reader: PRDiffReader
    @State private var nativeViewerEnabled: Bool
    @State private var nativeMovesEnabled: Bool
    @State private var nativeProtoHighlightingEnabled: Bool
    #if canImport(DiffViewer)
    @State private var contentsEnabled: Bool
    #endif

    init(model: ChatViewModel, url: String) {
        self.model = model
        _reader = StateObject(wrappedValue: model.prDiffs.reader(for: url))
        _nativeViewerEnabled = State(initialValue: model.isNativeDiffViewerEnabled)
        _nativeMovesEnabled = State(initialValue: model.isNativeDiffMovesEnabled)
        _nativeProtoHighlightingEnabled = State(initialValue: model.isNativeDiffProtoHighlightingEnabled)
        #if canImport(DiffViewer)
        _contentsEnabled = State(initialValue: model.isPrFileContentsEnabled)
        #endif
    }

    var body: some View {
        diffContent
            .onAppear { load(refresh: false) }
            .onReceive(model.$featureFlags.map { flags in
                #if canImport(DiffViewer)
                flags.first(where: { $0.name == "native_diff_viewer" })?.enabled ?? true
                #else
                false
                #endif
            }.removeDuplicates()) { nativeViewerEnabled = $0 }
            #if canImport(DiffViewer)
            .onReceive(model.$featureFlags.map { flags in
                flags.first(where: { $0.name == "pr_file_contents_rpc" })?.enabled ?? true
            }.removeDuplicates()) { contentsEnabled = $0 }
            #endif
            .onReceive(model.$featureFlags.map { flags in
                #if canImport(DiffViewer)
                flags.first(where: { $0.name == "native_diff_moves" })?.enabled ?? true
                #else
                false
                #endif
            }.removeDuplicates()) { nativeMovesEnabled = $0 }
            .onReceive(model.$featureFlags.map { flags in
                flags.first(where: { $0.name == "native_diff_proto_highlighting" })?.enabled ?? true
            }.removeDuplicates()) { nativeProtoHighlightingEnabled = $0 }
    }

    private var diffContent: PRDiffContent {
        #if canImport(DiffViewer)
        PRDiffContent(url: reader.url, state: reader.state, nativeViewerEnabled: nativeViewerEnabled,
                      contentsEnabled: contentsEnabled, contents: model.prDiffs.contents,
                      nativeMovesEnabled: nativeMovesEnabled,
                      nativeProtoHighlightingEnabled: nativeProtoHighlightingEnabled,
                      refresh: { load(refresh: true) })
        #else
        PRDiffContent(url: reader.url, state: reader.state, nativeViewerEnabled: nativeViewerEnabled,
                      nativeMovesEnabled: nativeMovesEnabled,
                      nativeProtoHighlightingEnabled: nativeProtoHighlightingEnabled,
                      refresh: { load(refresh: true) })
        #endif
    }

    private func load(refresh: Bool) {
        reader.load(refresh: refresh) { url, refresh in
            model.engine.sendGetPRDiff(url: url, refresh: refresh)
        }
    }
}

struct PRDiffContent: View {
    let url: String
    let state: PRDiffReader.State
    var nativeViewerEnabled = false
    var contentsEnabled = true
    #if canImport(DiffViewer)
    var contents: PRFileContentsProvider? = nil
    var contentsOverride: (any DiffContentProvider)? = nil
    #endif
    var nativeMovesEnabled = true
    var nativeProtoHighlightingEnabled = true
    var initialSelectedPath: String? = nil
    let refresh: () -> Void
    @AppStorage(PRDiffLayout.preferenceKey, store: BossDefaults.store) private var layout = PRDiffLayout.unified
    #if canImport(DiffViewer)
    @AppStorage(PRDiffLayout.wrapLinesPreferenceKey, store: BossDefaults.store) private var wrapLines = true
    @AppStorage(PRDiffLayout.syntaxContextPreferenceKey, store: BossDefaults.store) private var syntaxContext = true
    #endif
    @State private var selectedPath: String?
    #if canImport(DiffViewer)
    @State private var scrollTarget: DiffFileID?
    @State private var surfaceID = UUID()
    @State private var moves = DiffMoves.empty
    #endif

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header.padding(12)
            Divider()
            switch state {
            case .idle, .loading:
                ProgressView("Loading diff…").frame(maxWidth: .infinity, maxHeight: .infinity)
            case .failed(let message):
                ContentUnavailableView("Couldn’t load diff", systemImage: "exclamationmark.triangle",
                                       description: Text(message))
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            case .loaded(let diff):
                if diff.files.isEmpty {
                    ContentUnavailableView("No changed files", systemImage: "doc",
                                           description: Text("This pull request has no file changes."))
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    files(diff)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .accessibilityIdentifier("pr-diff")
        .onAppear {
            if selectedPath == nil, let initialSelectedPath {
                selectedPath = initialSelectedPath
                #if canImport(DiffViewer)
                if nativeViewerEnabled, case .loaded(let snapshot) = state,
                   let file = snapshot.files.first(where: { $0.path == initialSelectedPath }) {
                    scrollTarget = PRDiffDocumentAdapter.fileID(file)
                }
                #endif
            }
        }
        #if canImport(DiffViewer)
        .onChange(of: state) { _, new in
            switch new {
            case .idle, .loading, .failed:
                contents?.cancel(owner: surfaceID)
            case .loaded:
                break
            }
        }
        .onDisappear { contents?.cancel(owner: surfaceID) }
        #endif
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(pullRequestLinkLabel(for: url, ambiguousRepoNames: nil) ?? url)
                    .font(.headline).lineLimit(1).truncationMode(.middle)
                Spacer(minLength: 8)
                Button(action: refresh) { Label("Refresh", systemImage: "arrow.clockwise") }
                    .disabled(state == .loading)
                    .accessibilityIdentifier("pr-diff-refresh")
                if let link = URL(string: url) { Link("Open on GitHub", destination: link) }
            }
            if case .loaded(let diff) = state {
                HStack(spacing: 8) {
                    Text("\(diff.baseSha.prefix(7))…\(diff.headSha.prefix(7))")
                        .font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    Text("as of \(FriendlyDate.display(diff.fetchedAt))")
                        .font(.caption).foregroundStyle(.secondary)
                        .help(FriendlyDate.absolute(diff.fetchedAt) ?? "")
                }
            }
        }
    }

    private func files(_ snapshot: PRDiffSnapshot) -> some View {
        let files = snapshot.files
        let selected = files.first { $0.path == selectedPath } ?? files[0]
        let listHeight = min(240, max(70, CGFloat(files.count) * 26))
        return VSplitView {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(files) { file in
                        HStack(spacing: 8) {
                            Button { select(file) } label: {
                                fileRow(file)
                                    .padding(.horizontal, 12).padding(.vertical, 5)
                                    .background(file.path == selected.path ? Color.accentColor.opacity(0.14) : .clear)
                                    .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("pr-diff-file:\(file.path)")
                            .accessibilityAddTraits(file.path == selected.path ? [.isSelected] : [])
                            #if canImport(DiffViewer)
                            if let origin = mostlyMovedOrigin(file),
                               let label = moves.fileSummary(for: PRDiffDocumentAdapter.fileID(file))?.label {
                                Button {
                                    selectOrigin(origin, in: files)
                                } label: {
                                    Text(label)
                                        .font(.caption)
                                        .foregroundStyle(Color(nsColor: DiffTheme.system.moveText))
                                }
                                .buttonStyle(.plain)
                                .help(label)
                                .padding(.trailing, 12)
                                .accessibilityIdentifier("pr-diff-moved-from:\(file.path)")
                            }
                            #endif
                        }
                    }
                }
            }
            .frame(minHeight: 70, idealHeight: min(150, listHeight), maxHeight: listHeight)
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    Text(selected.previousPath.map { "\($0) → \(selected.path)" } ?? selected.path)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 8)
                    if nativeViewerEnabled {
                        #if canImport(DiffViewer)
                        Toggle("Code context", isOn: $syntaxContext)
                            .toggleStyle(.checkbox)
                            .help("Show the enclosing code around changes. Files already on screen stay in place; their header offers Show code context.")
                            .accessibilityIdentifier("pr-diff-syntax-context")
                        if DiffLineWrapping.supportsWrapping(path: selected.path) {
                            Toggle("Wrap", isOn: $wrapLines)
                                .toggleStyle(.checkbox)
                                .fixedSize()
                                .help("Wrap Markdown files and prose in comments and multi-line strings")
                                .accessibilityIdentifier("pr-diff-wrap")
                        }
                        #endif
                        Picker("Diff layout", selection: $layout) {
                            Text("Unified").tag(PRDiffLayout.unified)
                            Text("Side by side").tag(PRDiffLayout.sideBySide)
                        }
                        .pickerStyle(.segmented)
                        .labelsHidden()
                        .fixedSize(horizontal: true, vertical: false)
                        .layoutPriority(1)
                        .accessibilityIdentifier("pr-diff-layout")
                    }
                }
                .padding(10)
                Divider()
                patch(selected, snapshot: snapshot)
            }
            .frame(minHeight: 120, maxHeight: .infinity)
        }
    }

    private func select(_ file: PRDiffFile) {
        selectedPath = file.path
        #if canImport(DiffViewer)
        if nativeViewerEnabled {
            scrollTarget = PRDiffDocumentAdapter.fileID(file)
        }
        #endif
    }

    #if canImport(DiffViewer)
    private func selectOrigin(_ origin: DiffFileID, in files: [PRDiffFile]) {
        if let path = PRDiffDocumentAdapter.path(for: origin, in: files) {
            selectedPath = path
        }
        scrollTarget = origin
    }

    private func mostlyMovedOrigin(_ file: PRDiffFile) -> DiffFileID? {
        guard nativeViewerEnabled, nativeMovesEnabled, file.status == "added" else { return nil }
        let summary = moves.fileSummary(for: PRDiffDocumentAdapter.fileID(file))
        guard summary?.isMostlyMoved == true else { return nil }
        return summary?.primaryOrigin
    }
    #endif

    @ViewBuilder
    private func patch(_ file: PRDiffFile, snapshot: PRDiffSnapshot) -> some View {
        #if canImport(DiffViewer)
        if nativeViewerEnabled {
            PRDiffNativeView(snapshot: snapshot, layout: layout, showsMoves: nativeMovesEnabled,
                             wrapsLines: wrapLines,
                             syntaxContext: syntaxContext,
                             highlightsProto: nativeProtoHighlightingEnabled,
                             scrollTarget: $scrollTarget,
                             contents: contentsOverride
                                ?? contents?.binding(snapshot, enabled: contentsEnabled, owner: surfaceID),
                             onVisibleFileChange: { id in
                if let path = PRDiffDocumentAdapter.path(for: id, in: snapshot.files) {
                    selectedPath = path
                }
            }, onMovesChange: { moves = $0 })
        } else {
            PRDiffPatch(file: file).id(file.path)
        }
        #else
        PRDiffPatch(file: file).id(file.path)
        #endif
    }

    private func fileRow(_ file: PRDiffFile) -> some View {
        HStack(spacing: 8) {
            Text(prDiffFileListTitle(file)).font(.system(.caption, design: .monospaced))
                .lineLimit(1).truncationMode(.middle).help(prDiffFileListTitle(file))
            Spacer(minLength: 8)
            Text(file.status.capitalized).font(.caption).foregroundStyle(.secondary)
            Text("+\(file.additions)").foregroundStyle(.green)
            Text("−\(file.deletions)").foregroundStyle(.red)
            #if canImport(DiffViewer)
            if nativeViewerEnabled, nativeMovesEnabled {
                let count = moves.movedLineCount(in: PRDiffDocumentAdapter.fileID(file))
                if count > 0 {
                    Text("\(count) moved").foregroundStyle(Color(nsColor: DiffTheme.system.moveText))
                }
            }
            #endif
        }
        .font(.caption.monospacedDigit())
    }
}

private struct PRDiffPatch: View {
    let file: PRDiffFile

    var body: some View {
        ScrollView([.horizontal, .vertical]) {
            if let patch = file.patch, file.omissionReason == nil {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(patch.components(separatedBy: "\n").enumerated()), id: \.offset) { _, line in
                        Text(line.isEmpty ? " " : line)
                            .foregroundStyle(color(for: line))
                            .fixedSize(horizontal: true, vertical: false)
                    }
                }
                .font(.system(size: 12, design: .monospaced))
                .textSelection(.enabled)
                .padding(12)
            } else {
                Text(file.placeholder).font(.callout).foregroundStyle(.secondary).padding(12)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private func color(for line: String) -> Color {
        if line.hasPrefix("@@") { return .secondary }
        if line.hasPrefix("+") { return .green }
        if line.hasPrefix("-") { return .red }
        return .primary
    }
}

func prDiffFileListTitle(_ file: PRDiffFile) -> String {
    if file.status == "renamed", let previous = file.previousPath, previous != file.path {
        return "\(previous) → \(file.path)"
    }
    return file.path
}
