import SwiftUI

enum PRDiffLayout: String, CaseIterable {
    case unified
    case sideBySide

    static let preferenceKey = "prDiff.layout"
    // Keep the existing defaults key so saved user preferences carry over.
    static let wrapLinesPreferenceKey = "prDiff.wrapMarkdown"
    static let syntaxContextPreferenceKey = "prDiff.syntaxContext"
}

#if canImport(DiffViewer)
import DiffHighlighting
import DiffModel
import DiffViewer

/// One compiled-query cache for every open Boss diff surface.
enum PRDiffHighlighter {
    static let shared = DiffHighlighter()

    static func highlighter(highlightsProto: Bool) -> any SyntaxHighlighting {
        highlightsProto ? shared : PRDiffPlainProtoHighlighter(base: shared)
    }
}

/// Restores plain text for `.proto` files when their highlighting is switched off.
struct PRDiffPlainProtoHighlighter: SyntaxHighlighting {
    let base: any SyntaxHighlighting

    func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?,
                    newContents: Data?, language: String) async throws -> DiffSyntaxHighlights {
        try await highlights(document: document, file: file, oldContents: oldContents,
                             newContents: newContents, language: language, includingContext: true)
    }

    func highlights(document: DiffDocument, file: DiffFileID, oldContents: Data?, newContents: Data?,
                    language: String, includingContext: Bool) async throws -> DiffSyntaxHighlights {
        guard HighlightLanguage(name: language) != .proto else {
            return DiffSyntaxHighlights(lines: [:], oldStatus: .unsupportedLanguage,
                                        newStatus: .unsupportedLanguage)
        }
        return try await base.highlights(document: document, file: file, oldContents: oldContents,
                                         newContents: newContents, language: language,
                                         includingContext: includingContext)
    }
}

/// Parse the whole snapshot off the main actor. File clicks scroll this document
/// instead of replacing it.
struct PRDiffNativeView: View {
    let snapshot: PRDiffSnapshot
    let layout: PRDiffLayout
    var showsMoves = true
    var wrapsLines = true
    var syntaxContext = true
    var highlightsProto = true
    @Binding var scrollTarget: DiffFileID?
    var contents: (any DiffContentProvider)? = nil
    let onVisibleFileChange: (DiffFileID) -> Void
    var onMovesChange: ((DiffMoves) -> Void)? = nil
    @State private var prepared: Prepared?

    private struct Prepared {
        let snapshot: PRDiffSnapshot
        let document: DiffDocument
    }

    /// The viewer takes a new highlighter up with its next document, so a
    /// change of highlighter rebuilds the document too.
    private struct Preparation: Equatable {
        let snapshot: PRDiffSnapshot
        let highlightsProto: Bool
        let syntaxContext: Bool
    }

    var body: some View {
        Group {
            if let prepared, prepared.snapshot == snapshot {
                DiffView(document: prepared.document,
                         mode: layout == .sideBySide ? .sideBySide : .unified,
                         highlighter: PRDiffHighlighter.highlighter(highlightsProto: highlightsProto),
                         contents: contents,
                         scrollTarget: $scrollTarget,
                         onVisibleFileChange: { id in
                             onVisibleFileChange(id)
                         },
                         showsMoves: showsMoves,
                         contextPolicy: syntaxContext ? .syntax() : .patch,
                         wrapsLines: wrapsLines,
                         onMovesChange: onMovesChange)
                    .accessibilityIdentifier("pr-diff-native")
            } else {
                ProgressView("Preparing diff…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: Preparation(snapshot: snapshot, highlightsProto: highlightsProto, syntaxContext: syntaxContext)) {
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
