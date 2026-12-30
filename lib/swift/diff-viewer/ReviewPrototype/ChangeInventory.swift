import DiffHighlighting
import DiffViewer
import SwiftUI

struct ChangeInventory: View {
    @ObservedObject var state: ReviewState
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        GeometryReader { geometry in
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    VStack(alignment: .leading, spacing: 5) {
                        Text(verbatim: "Every change in PR #\(state.sample.id)").font(.system(size: 18, weight: .semibold))
                        Text("Guide coverage is a starting point. Every file and hunk remains here.")
                            .font(.system(size: 12)).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Back to reading") { state.closeInventory() }
                }.padding(18)
                Divider()
                if geometry.size.width < 800 {
                    inventory.frame(height: 190)
                    Divider()
                    fileDetail
                } else {
                    HStack(spacing: 0) {
                        inventory.frame(width: 320)
                        Divider()
                        fileDetail
                    }
                }
            }
            .background(ReviewStyle.paper)
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12).stroke(.quaternary))
            .shadow(color: .black.opacity(0.15), radius: 16)
        }
    }

    private var inventory: some View {
        VStack(alignment: .leading, spacing: 10) {
            TextField("Find a file…", text: $state.query).textFieldStyle(.roundedBorder)
            Toggle("Beyond the guide only", isOn: Binding(
                get: { state.onlyUncovered },
                set: { state.openInventory(onlyUncovered: $0) }
            )).font(.system(size: 12))
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 5) {
                    ForEach(paths, id: \.self) { path in
                        Button { state.selectFile(path) } label: {
                            VStack(alignment: .leading, spacing: 5) {
                                Text(path.components(separatedBy: "/").last ?? path)
                                    .font(.system(size: 12, weight: .medium))
                                Text(path).font(.system(size: 10)).foregroundStyle(.secondary).lineLimit(2)
                                HStack {
                                    Text(state.sample.uncovered.contains(path) ? "Beyond the guide" : "Linked from guide")
                                    Spacer()
                                    if state.reviewed.contains("\(state.sample.id):\(path)") { Image(systemName: "checkmark.circle.fill") }
                                }.font(.system(size: 10)).foregroundStyle(ReviewStyle.accent)
                            }.padding(10).frame(maxWidth: .infinity, alignment: .leading)
                                .background(state.currentPath == path ? ReviewStyle.accent.opacity(0.1) : .clear,
                                            in: RoundedRectangle(cornerRadius: 8))
                        }.buttonStyle(.plain)
                    }
                    if paths.isEmpty { Text("No files match this filter.").font(.system(size: 12)).foregroundStyle(.secondary) }
                }
            }
            Text("\(paths.count) of \(state.sample.paths.count) files · all original hunks")
                .font(.system(size: 10)).foregroundStyle(.secondary)
        }.padding(14)
    }

    private var fileDetail: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text(state.currentPath).font(.system(size: 11, design: .monospaced)).textSelection(.enabled)
                Spacer()
                Button("Comment on line") { state.linePickerOpen = true }
                Button(state.reviewed.contains("\(state.sample.id):\(state.currentPath)") ? "Reviewed ✓" : "Mark reviewed") {
                    let key = "\(state.sample.id):\(state.currentPath)"
                    if !state.reviewed.insert(key).inserted { state.reviewed.remove(key) }
                }
            }.padding(14)
            DiffView(document: state.fileDocument, theme: colorScheme == .dark ? .dark : .light,
                     highlighter: ReviewStyle.highlighter)
                .overlay { if state.linePickerOpen { LinePicker(state: state) } }
            if state.feedbackAnchor != nil { FeedbackPanel(state: state) }
        }
    }

    private var paths: [String] {
        (state.onlyUncovered ? state.sample.uncovered : state.sample.paths)
            .filter { state.query.isEmpty || $0.localizedCaseInsensitiveContains(state.query) }
    }
}
