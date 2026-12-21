import SwiftUI

enum PRDiffLayout: String, CaseIterable {
    case unified
    case sideBySide

    static let preferenceKey = "prDiff.layout"
    static let wrapMarkdownPreferenceKey = "prDiff.wrapMarkdown"
}

#if canImport(DiffViewer)
import DiffHighlighting
import DiffModel
import DiffViewer

/// One compiled-query cache for every open Boss diff surface.
enum PRDiffHighlighter {
    static let shared = DiffHighlighter()
}

/// Parse the whole snapshot off the main actor. File clicks scroll this document
/// instead of replacing it.
struct PRDiffNativeView: View {
    let snapshot: PRDiffSnapshot
    let layout: PRDiffLayout
    var showsMoves = true
    var wrapsLines = true
    @Binding var scrollTarget: DiffFileID?
    var contents: (any DiffContentProvider)? = nil
    let onVisibleFileChange: (DiffFileID) -> Void
    var onMovesChange: ((DiffMoves) -> Void)? = nil
    @State private var prepared: Prepared?

    private struct Prepared {
        let snapshot: PRDiffSnapshot
        let document: DiffDocument
    }

    var body: some View {
        Group {
            if let prepared, prepared.snapshot == snapshot {
                DiffView(document: prepared.document,
                         mode: layout == .sideBySide ? .sideBySide : .unified,
                         highlighter: PRDiffHighlighter.shared,
                         contents: contents,
                         scrollTarget: $scrollTarget,
                         onVisibleFileChange: { id in
                             onVisibleFileChange(id)
                         },
                         showsMoves: showsMoves,
                         wrapsLines: wrapsLines,
                         onMovesChange: onMovesChange)
                    .accessibilityIdentifier("pr-diff-native")
            } else {
                ProgressView("Preparing diff…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: snapshot) {
            let snapshot = snapshot
            let document = await Task.detached(priority: .userInitiated) {
                PRDiffDocumentAdapter.document(snapshot)
            }.value
            guard !Task.isCancelled else { return }
            prepared = Prepared(snapshot: snapshot, document: document)
        }
    }
}
#endif
