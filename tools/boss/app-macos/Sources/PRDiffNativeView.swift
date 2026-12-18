import SwiftUI

enum PRDiffLayout: String, CaseIterable {
    case unified
    case sideBySide

    static let preferenceKey = "prDiff.layout"
}

#if canImport(DiffViewer)
import DiffHighlighting
import DiffModel
import DiffViewer

/// Parse only when the selected file changes, away from the main actor.
/// Ordinary model updates and layout changes reuse the immutable document.
struct PRDiffNativeView: View {
    let file: PRDiffFile
    let layout: PRDiffLayout
    @State private var prepared: Prepared?
    @State private var highlighter = DiffHighlighter()

    private struct Prepared {
        let file: PRDiffFile
        let document: DiffDocument
    }

    var body: some View {
        Group {
            if let prepared, prepared.file == file {
                DiffView(document: prepared.document,
                         mode: layout == .sideBySide ? .sideBySide : .unified,
                         highlighter: highlighter)
                    .accessibilityIdentifier("pr-diff-native")
            } else {
                ProgressView("Preparing diff…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: file) {
            let input = file
            let document = await Task.detached(priority: .userInitiated) {
                DiffDocument(files: [PRDiffDocumentAdapter.input(input)])
            }.value
            guard !Task.isCancelled else { return }
            prepared = Prepared(file: input, document: document)
        }
    }
}
#endif
