import DiffCommenting
import DiffModel
import SwiftUI

/// Markdown files and prose lines inside comments and multi-line strings wrap
/// by default in `DiffView`.
public enum DiffLineWrapping {
    public static func wrapsMarkdown(path: String?) -> Bool {
        LineText.wrapsMarkdown(path: path)
    }

    /// True for Markdown files and source files whose extension is parsed for
    /// prose wrapping in comments and multi-line strings.
    public static func supportsWrapping(path: String?) -> Bool {
        LineText.supportsWrapping(path: path)
    }
}

/// `DiffNSView` for SwiftUI. Keep the document in state and build it off the
/// main thread: every new instance is laid out again.
public struct DiffView: NSViewRepresentable {
    private let document: DiffDocument
    private let mode: DiffMode
    private let theme: DiffTheme
    private let highlighter: (any SyntaxHighlighting)?
    private let contents: (any DiffContentProvider)?
    @Binding private var scrollTarget: DiffFileID?
    private let onVisibleFileChange: ((DiffFileID) -> Void)?
    private let contextPolicy: DiffContextPolicy
    private let showsMoves: Bool
    private let wrapsLines: Bool
    private let onMovesChange: ((DiffMoves) -> Void)?
    private let annotations: [DiffAnnotation]
    private let onAnnotationEvent: ((DiffAnnotationEvent) -> Void)?
    private let pickedRange: Binding<DiffLineRange?>?
    private let onPickedLinesChange: ((DiffPickedLines?) -> Void)?
    private let marks: [DiffLineMark]
    private let onMarkClick: ((DiffLineMark) -> Void)?
    private let inlineContent: [DiffInlineContent]
    private let onInlineContentMissing: (([String]) -> Void)?
    private let commenting: (any DiffCommentBackend)?
    private let commentDrafts: (any DiffCommentDraftStore)?
    private let commentMessage: ((DiffCommentMessage, DiffConversation) -> AnyView)?

    /// Set `scrollTarget` to bring a file to the top. The view sets it back to
    /// nil, so the same file can be asked for again. Source text is coloured by
    /// `highlighter`, with what `contents` supplies for files near the viewport;
    /// a change to either takes effect with the next document. `showsMoves`
    /// (default true) restyles moved lines; turning it off restores added and
    /// removed colours without reopening the diff. `wrapsLines` (default true)
    /// soft-wraps Markdown files and prose inside comments and multi-line
    /// strings inside the column; code and mixed lines never wrap.
    /// `annotations` marks names, and `onAnnotationEvent` reports what the user
    /// does with them, as on `DiffNSView`, a turn of the main actor later.
    /// `inlineContent` places host views below addressed lines;
    /// `onInlineContentMissing` reports the identifiers whose line is gone
    /// after a document change. `commenting` turns on conversations on the
    /// diff's lines, as on `DiffNSView`: lines can then be picked without a
    /// `pickedRange` binding. `commentDrafts` replaces where unsent text is
    /// kept, and `commentMessage` how the body of a message is drawn.
    public init(document: DiffDocument, mode: DiffMode = .unified, theme: DiffTheme = .system,
                highlighter: (any SyntaxHighlighting)? = nil, contents: (any DiffContentProvider)? = nil,
                scrollTarget: Binding<DiffFileID?> = .constant(nil),
                onVisibleFileChange: ((DiffFileID) -> Void)? = nil,
                showsMoves: Bool = true,
                contextPolicy: DiffContextPolicy = .patch,
                wrapsLines: Bool = true,
                onMovesChange: ((DiffMoves) -> Void)? = nil,
                annotations: [DiffAnnotation] = [],
                onAnnotationEvent: ((DiffAnnotationEvent) -> Void)? = nil,
                pickedRange: Binding<DiffLineRange?>? = nil,
                onPickedLinesChange: ((DiffPickedLines?) -> Void)? = nil,
                marks: [DiffLineMark] = [],
                onMarkClick: ((DiffLineMark) -> Void)? = nil,
                inlineContent: [DiffInlineContent] = [],
                onInlineContentMissing: (([String]) -> Void)? = nil,
                commenting: (any DiffCommentBackend)? = nil,
                commentDrafts: (any DiffCommentDraftStore)? = nil,
                commentMessage: ((DiffCommentMessage, DiffConversation) -> AnyView)? = nil) {
        self.document = document
        self.mode = mode
        self.theme = theme
        self.highlighter = highlighter
        self.contents = contents
        _scrollTarget = scrollTarget
        self.onVisibleFileChange = onVisibleFileChange
        self.contextPolicy = contextPolicy
        self.showsMoves = showsMoves
        self.wrapsLines = wrapsLines
        self.onMovesChange = onMovesChange
        self.annotations = annotations
        self.onAnnotationEvent = onAnnotationEvent
        self.pickedRange = pickedRange
        self.onPickedLinesChange = onPickedLinesChange
        self.marks = marks
        self.onMarkClick = onMarkClick
        self.inlineContent = inlineContent
        self.onInlineContentMissing = onInlineContentMissing
        self.commenting = commenting
        self.commentDrafts = commentDrafts
        self.commentMessage = commentMessage
    }

    @MainActor
    public final class Coordinator {
        var handledTarget: DiffFileID?
        var scrollTarget: Binding<DiffFileID?> = .constant(nil)
        var onVisibleFileChange: ((DiffFileID) -> Void)?
        var onMovesChange: ((DiffMoves) -> Void)?
        var onAnnotationEvent: ((DiffAnnotationEvent) -> Void)?
        var pickedRange: Binding<DiffLineRange?>?
        var onPickedLinesChange: ((DiffPickedLines?) -> Void)?
        var onMarkClick: ((DiffLineMark) -> Void)?
        var onInlineContentMissing: (([String]) -> Void)?

        package func reportVisibleFile(_ file: DiffFileID, in view: DiffNSView) {
            guard view.visibleFile == file else { return }
            if let target = scrollTarget.wrappedValue,
               target != handledTarget, target != file { return }
            onVisibleFileChange?(file)
        }
    }

    public func makeCoordinator() -> Coordinator { Coordinator() }

    public func makeNSView(context: Context) -> DiffNSView {
        makeView(coordinator: context.coordinator)
    }

    public func updateNSView(_ view: DiffNSView, context: Context) {
        update(view, coordinator: context.coordinator)
    }

    public static func dismantleNSView(_ view: DiffNSView, coordinator: Coordinator) {
        view.cancelContents()
    }

    package func makeView(coordinator: Coordinator) -> DiffNSView {
        let view = DiffNSView(theme: theme, mode: mode)
        view.onVisibleFileChange = { [weak coordinator, weak view] file in
            // Hosts set state here, which is not allowed during a view update.
            Task { [weak coordinator, weak view] in
                // A newer scroll or file click may have overtaken this event
                // while it waited for the main actor. Never restore that old
                // selection, including before the new click reaches update.
                guard let coordinator, let view else { return }
                coordinator.reportVisibleFile(file, in: view)
            }
        }
        view.onMovesChange = { [weak coordinator] moves in
            Task { coordinator?.onMovesChange?(moves) }
        }
        view.onAnnotationEvent = { [weak coordinator] event in
            // Some events arise during a view update, when state cannot be set.
            Task { coordinator?.onAnnotationEvent?(event) }
        }
        view.onPickedRangeChange = { [weak coordinator] range in
            coordinator?.pickedRange?.wrappedValue = range
        }
        view.onPickedLinesChange = { [weak coordinator] picked in
            coordinator?.onPickedLinesChange?(picked)
        }
        view.onMarkClick = { [weak coordinator] mark in
            coordinator?.onMarkClick?(mark)
        }
        view.onInlineContentMissing = { [weak coordinator] ids in
            coordinator?.onInlineContentMissing?(ids)
        }
        return view
    }

    package func update(_ view: DiffNSView, coordinator: Coordinator) {
        coordinator.scrollTarget = $scrollTarget
        coordinator.onVisibleFileChange = onVisibleFileChange
        coordinator.onMovesChange = onMovesChange
        coordinator.onAnnotationEvent = onAnnotationEvent
        coordinator.pickedRange = pickedRange
        coordinator.onPickedLinesChange = onPickedLinesChange
        coordinator.onMarkClick = onMarkClick
        coordinator.onInlineContentMissing = onInlineContentMissing
        view.theme = theme
        view.mode = mode
        view.highlighter = highlighter
        view.contents = contents
        view.showsMoves = showsMoves
        view.wrapsLines = wrapsLines
        view.contextPolicy = contextPolicy
        view.linePickingEnabled = pickedRange != nil
        if let pickedRange {
            if view.pickedRange != pickedRange.wrappedValue {
                view.pickedRange = pickedRange.wrappedValue
            }
        } else if commenting == nil, view.pickedRange != nil {
            // With commenting on and no binding, the pick belongs to the
            // view: an update must not close the box being written in.
            view.pickedRange = nil
        }
        if let commentDrafts, commentDrafts !== view.commentDrafts { view.commentDrafts = commentDrafts }
        if commentMessage != nil || view.commentMessageContent != nil {
            view.commentMessageContent = commentMessage
        }
        if commenting !== view.commenting { view.commenting = commenting }
        if view.marks != marks { view.marks = marks }
        view.inlineContent = inlineContent
        view.document = document
        view.annotations = annotations
        guard let target = scrollTarget else {
            coordinator.handledTarget = nil
            return
        }
        guard target != coordinator.handledTarget else { return }
        coordinator.handledTarget = target
        view.scroll(to: target)
        let binding = $scrollTarget
        Task { binding.wrappedValue = nil }
    }
}
