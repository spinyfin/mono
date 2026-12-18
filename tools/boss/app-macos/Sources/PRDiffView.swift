import SwiftUI

/// Shared by the navigator tab and the value-keyed PR window.
struct PRDiffView: View {
    @ObservedObject var model: ChatViewModel
    @StateObject private var reader: PRDiffReader

    init(model: ChatViewModel, url: String) {
        self.model = model
        _reader = StateObject(wrappedValue: model.prDiffs.reader(for: url))
    }

    var body: some View {
        PRDiffContent(url: reader.url, state: reader.state, nativeViewerEnabled: model.isNativeDiffViewerEnabled) {
            load(refresh: true)
        }
            .onAppear { load(refresh: false) }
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
    let refresh: () -> Void
    @AppStorage(PRDiffLayout.preferenceKey, store: BossDefaults.store) private var layout = PRDiffLayout.unified
    @State private var selectedPath: String?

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
                    files(diff.files)
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .accessibilityIdentifier("pr-diff")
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

    private func files(_ files: [PRDiffFile]) -> some View {
        let selected = files.first { $0.path == selectedPath } ?? files[0]
        let listHeight = min(240, max(70, CGFloat(files.count) * 26))
        return VSplitView {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(files) { file in
                        Button { selectedPath = file.path } label: {
                            fileRow(file)
                                .padding(.horizontal, 12).padding(.vertical, 5)
                                .background(file.path == selected.path ? Color.accentColor.opacity(0.14) : .clear)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityAddTraits(file.path == selected.path ? [.isSelected] : [])
                    }
                }
            }
            .frame(minHeight: 70, idealHeight: min(150, listHeight), maxHeight: listHeight)
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    Text(selected.previousPath.map { "\($0) → \(selected.path)" } ?? selected.path)
                        .font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    Spacer(minLength: 8)
                    if nativeViewerEnabled {
                        Picker("Diff layout", selection: $layout) {
                            Text("Unified").tag(PRDiffLayout.unified)
                            Text("Side by side").tag(PRDiffLayout.sideBySide)
                        }
                        .pickerStyle(.segmented)
                        .frame(width: 220)
                        .accessibilityIdentifier("pr-diff-layout")
                    }
                }
                .padding(10)
                Divider()
                patch(selected).id(selected.path)
            }
            .frame(minHeight: 120, maxHeight: .infinity)
        }
    }

    @ViewBuilder
    private func patch(_ file: PRDiffFile) -> some View {
        #if canImport(DiffViewer)
        if nativeViewerEnabled {
            PRDiffNativeView(file: file, layout: layout)
        } else {
            PRDiffPatch(file: file)
        }
        #else
        PRDiffPatch(file: file)
        #endif
    }

    private func fileRow(_ file: PRDiffFile) -> some View {
        HStack(spacing: 8) {
            Text(file.path).font(.system(.caption, design: .monospaced))
                .lineLimit(1).truncationMode(.middle).help(file.path)
            Spacer(minLength: 8)
            Text(file.status.capitalized).font(.caption).foregroundStyle(.secondary)
            Text("+\(file.additions)").foregroundStyle(.green)
            Text("−\(file.deletions)").foregroundStyle(.red)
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
