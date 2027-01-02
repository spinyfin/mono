import AppKit
import DiffCommenting
import DiffModel
import SwiftUI

/// A scrolling diff, unified or side by side. Markdown files wrap inside their
/// column by default; other files do not wrap, and the gutter stays put while
/// their code scrolls sideways. Clicking a file header collapses or expands
/// the file. Source text can be selected with the mouse or keyboard and copied,
/// from one column at a time when side by side. `]` and `[` go to the next and
/// previous file, `n` and `p` to the next and previous hunk. `=` or `+` reveals
/// 20 more unchanged lines at the nearest gap, `*` the rest of that gap, and `-`
/// the file's original hunks.
@MainActor
public final class DiffNSView: NSView {
    /// Each new document snapshot is laid out again. Collapsed files and the
    /// place in the top file carry over to files with the same paths.
    public var document: DiffDocument? {
        didSet {
            if document?.snapshotID != oldValue?.snapshotID { reload() }
        }
    }

    public var theme: DiffTheme {
        didSet {
            if theme != oldValue { applyTheme() }
        }
    }

    /// Switching keeps the line at the top of the view and the collapsed files,
    /// and drops the selection.
    public var mode: DiffMode {
        didSet {
            if mode != oldValue { changeMode() }
        }
    }

    /// Colours source text as results arrive; without one it stays plain. Set
    /// before `document`: a change takes effect with the next snapshot.
    public var highlighter: (any SyntaxHighlighting)?

    /// Supplies the contents the document lacks, for files near the viewport.
    /// Set before `document`: a change takes effect with the next snapshot.
    public var contents: (any DiffContentProvider)?

    /// Initial context for files not yet drawn. Set before the next document.
    /// Default preserves the supplied patch; late parsing never expands a file
    /// that the reader has already seen.
    public var contextPolicy: DiffContextPolicy = .patch

    /// Called when a different file reaches the top of the view.
    public var onVisibleFileChange: ((DiffFileID) -> Void)?

    /// When false, moved lines keep ordinary added/removed styling. Changing it
    /// restyles the current document; it does not reopen it.
    public var showsMoves = true {
        didSet {
            if showsMoves != oldValue { updateMoveDisplay() }
        }
    }

    /// Soft-wraps Markdown files and prose in comments / multi-line strings
    /// inside the column. Code and mixed lines stay on one line. Default on;
    /// turning it off restores sideways scrolling for everything.
    public var wrapsLines = true {
        didSet {
            if wrapsLines != oldValue { changeWrapsLines() }
        }
    }

    /// Called when the move overlay is applied or cleared.
    public var onMovesChange: ((DiffMoves) -> Void)?

    public var linePickingEnabled: Bool = false {
        didSet {
            if linePickingEnabled != oldValue { rebuildDecorations() }
        }
    }

    public var pickedRange: DiffLineRange? {
        didSet {
            if pickedRange != oldValue {
                canvas.pickedRange = pickedRange
                if !isCommittingPick {
                    canvas.pickAnchor = pickedRange?.first
                    commentController?.pickChanged(focus: false)
                }
            }
        }
    }

    public var marks: [DiffLineMark] = [] {
        didSet {
            if marks != oldValue { rebuildDecorations() }
        }
    }

    public var onPickedRangeChange: ((DiffLineRange?) -> Void)?
    public var onPickedLinesChange: ((DiffPickedLines?) -> Void)?
    public var onMarkClick: ((DiffLineMark) -> Void)?

    /// The overlay currently shown. Empty while detection is still running or
    /// when `showsMoves` is false.
    public var moves: DiffMoves { model?.moves ?? .empty }

    /// Names to mark, on lines of `document`. They are not checked against the
    /// text, so replace them along with the document. Empty by default, when the
    /// view tracks no pointer movement and does no work for them.
    public var annotations: [DiffAnnotation] = [] {
        didSet {
            if annotations != oldValue { canvas.setAnnotations(annotations) }
        }
    }

    /// What the user does with `annotations`, and when to close what a host
    /// opened for it. Called on the main actor as it happens, possibly while the
    /// view is laying out: do not change the view from `dismissed`.
    public var onAnnotationEvent: ((DiffAnnotationEvent) -> Void)?

    /// Host content to insert below addressed lines, in the host's order. The
    /// viewer places and sizes it and keeps its state across scrolling, mode
    /// switches and document replacements.
    public var inlineContent: [DiffInlineContent] = [] {
        didSet { updateInlineContent() }
    }

    /// Called once for each content item whose addressed line is absent after
    /// a document or content change. The item is hidden, never moved to a
    /// nearby line.
    public var onInlineContentMissing: (([String]) -> Void)?

    /// Turns on conversations on the diff's lines. The backend supplies the
    /// actions a reader can take on picked lines and the conversations to
    /// show, and receives what the reader writes. Nil, the default, adds
    /// nothing to the view.
    public var commenting: (any DiffCommentBackend)? {
        didSet { if commenting !== oldValue { commentingBackendChanged() } }
    }
    /// Where unsent text is kept. Replace it to keep drafts across launches.
    public var commentDrafts: any DiffCommentDraftStore = DiffCommentMemoryDrafts() {
        didSet { commentController?.drafts = commentDrafts }
    }
    /// Replaces how the body of a message is drawn. The view still draws the
    /// author, the time and the controls around it.
    public var commentMessageContent: ((DiffCommentMessage, DiffConversation) -> AnyView)? {
        didSet {
            guard commentMessageContent != nil || oldValue != nil else { return }
            commentController?.style.messageContent = commentMessageContent
        }
    }
    /// Exists only while `commenting` is set.
    package var commentController: DiffCommentController?
    /// Set by a new document until commenting has looked its places up again.
    var commentDocumentChanged = false
    /// Files whose contents were asked for and could not be used, so the
    /// lines outside their patch will not become readable.
    var contextGaveUp: Set<Int> = []

    /// The file at the top of the view, or the last one `scroll(to:)` asked for
    /// until the view scrolls again.
    public private(set) var visibleFile: DiffFileID?

    package let scrollView = NSScrollView()
    package let canvas = DiffCanvasView()
    package let stickyHeader = StickyHeaderView()

    package var model: DiffLayout? {
        didSet {
            canvas.layoutModel = model
            stickyHeader.layoutModel = model
            if model?.inlineItems.isEmpty == false || !canvas.inlineViews.isEmpty {
                canvas.needsLayout = true
            }
            if !suppressAnnotationDismissal {
                canvas.dismissAnnotations(.geometryChanged)
            }
        }
    }
    private var suppressAnnotationDismissal = false
    /// Kept while the offset stays put, so a file too near the end to reach the
    /// top still counts as visible after it is asked for.
    var request: (file: Int, offset: CGFloat)?
    /// The hunk last gone to, while the view stays where that put it.
    package var hunkCursor: (row: DiffRowPosition, offset: CGFloat)?
    package var markCursor: (address: DiffLineAddress, offset: CGFloat)?
    package var lineCursor: DiffLineAddress? {
        didSet { canvas.lineCursor = lineCursor }
    }
    private var isCommittingPick = false
    /// What the last mode switch kept at the top.
    var modeAnchor: DiffTopAnchor?
    /// Where `copy` writes.
    package var pasteboard = NSPasteboard.general
    /// A scroll asked for before the view had a size.
    private var pendingTarget: DiffFileID?
    /// The widest text seen, which sizes horizontal scrolling.
    private var textWidth: CGFloat = 0
    private var lastOriginX: CGFloat = 0
    /// Tells a scroll from a resize.
    private var lastClipBounds = CGRect.zero
    private var measuring = false
    private var measurementGeneration: UInt64 = 0
    /// The longest the first draw of a file is held for its syntax context:
    /// two frames.
    package var contextWait = Duration.milliseconds(32)
    var isAwaitingContext = false
    /// Set while the content has changed but the offset is not yet where it
    /// belongs, so no file is reported for it.
    private(set) var isRepositioning = false
    /// Items represented by `inlineContent`, kept so a new document can check
    /// that their lines still exist.
    var inlineItems: [DiffInlineItem] = []
    var reportedInlineMissing: Set<String> = []
    var inlineMissingReportScheduled = false
    var inlineEscapeMonitor: Any?

    /// Drops a stale overlay when the document or the option changes.
    private var moveGeneration = 0
    /// The off-main-thread match currently running, cancelled when replaced.
    private var moveDetectionTask: Task<DiffMoves, Never>?
    /// Coalesced flush for off-screen wrapping Markdown files after a resize.
    private var wrapFlushTask: Task<Void, Never>?
    /// True while detection is running off the main thread.
    private var moveDetectionPending = false
    /// True after reload until the first layout has scheduled detection.
    private var startMovesAfterLayout = false
    /// Off-main-thread matching, last overlay only.
    package private(set) var lastMoveDetectionMS: Double?
    /// Main-thread overlay apply, last overlay only.
    package private(set) var lastOverlayApplyMS: Double?

    /// False while changed words, line widths, colour, computed diffs or the
    /// move overlay are still on their way. First paint does not wait for this.
    public var isSettled: Bool {
        !measuring && !moveDetectionPending && !startMovesAfterLayout && wrapFlushTask == nil
            && canvas.words?.isIdle != false && canvas.syntax?.isIdle != false
            && !canvas.inlineLayoutPending
    }

    /// Stops contents fetches for this document. Called when SwiftUI removes
    /// the view, and when a new snapshot replaces the document.
    public func cancelContents() {
        wrapFlushTask?.cancel()
        wrapFlushTask = nil
        canvas.syntax?.cancel()
        contents?.cancel()
        cancelMoveDetection()
    }

    public override var isFlipped: Bool { true }

    /// Shows behind scrollers that take their own space.
    public override func draw(_ dirtyRect: NSRect) {
        theme.background.setFill()
        dirtyRect.fill()
    }

    public init(frame: NSRect = .zero, theme: DiffTheme = .system, mode: DiffMode = .unified,
                highlighter: (any SyntaxHighlighting)? = nil, contents: (any DiffContentProvider)? = nil) {
        self.theme = theme
        self.mode = mode
        self.highlighter = highlighter
        self.contents = contents
        super.init(frame: frame)
        wantsLayer = true
        clipsToBounds = true

        scrollView.hasVerticalScroller = true
        scrollView.hasHorizontalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.documentView = canvas
        addSubview(scrollView)
        addSubview(stickyHeader)
        stickyHeader.isHidden = true
        stickyHeader.scrollView = scrollView

        canvas.onClickHeader = { [weak self] in self?.toggle(file: $0) }
        canvas.onClickMoveLabel = { [weak self] in self?.scroll(to: $0) }
        canvas.onClickSourceFile = { [weak self] in self?.scroll(to: $0) }
        canvas.onClickContext = { [weak self] in
            self?.expandContextFromControl($0.amount, file: $0.file, gap: $0.gap)
        }
        canvas.onToggleContext = { [weak self] in self?.toggleExtraContext(file: $0) }
        canvas.onLineCursorChange = { [weak self] in self?.lineCursor = $0 }
        canvas.onPickRange = { [weak self] range in self?.commitPickedRange(range) }
        canvas.onMarkClick = { [weak self] mark in
            if DiffCommentID.owns(mark.id), let controller = self?.commentController {
                controller.clicked(mark)
            } else {
                self?.onMarkClick?(mark)
            }
        }
        canvas.onPickDragEnd = { [weak self] in self?.commentController?.focusComposer() }
        canvas.onMarkNavigate = { [weak self] forward in self?.showMark(forward: forward) }
        canvas.onMouseDown = { [weak self] in
            guard let self else { return }
            window?.makeFirstResponder(self)
        }
        canvas.onAnnotationEvent = { [weak self] in self?.onAnnotationEvent?($0) }
        canvas.onPerformAnnotation = { [weak self] in self?.performAnnotation($0, by: .accessibility) ?? false }
        stickyHeader.onClick = { [weak self] in self?.toggle(file: $0) }
        stickyHeader.onClickSourceFile = { [weak self] in self?.scroll(to: $0) }
        stickyHeader.onToggleContext = { [weak self] in self?.toggleExtraContext(file: $0) }
        canvas.onWiderContent = { [weak self] width in
            // Resizing during a draw is not allowed.
            Task { self?.widen(to: width) }
        }
        canvas.onInlineMeasurements = { [weak self] measurements in
            self?.applyInlineMeasurements(measurements)
        }

        let clip = scrollView.contentView
        clip.postsBoundsChangedNotifications = true
        clip.postsFrameChangedNotifications = true
        for name in [NSView.boundsDidChangeNotification, NSView.frameDidChangeNotification] {
            NotificationCenter.default.addObserver(self, selector: #selector(clipDidChange), name: name, object: clip)
        }
        let surface = ObjectIdentifier(self)
        let fontSize = theme.fontSize
        FontWarmUpTrace.observer?(surface, fontSize, "surface.metrics.begin")
        applyTheme()
        FontWarmUpTrace.observer?(surface, fontSize, "surface.metrics.end")

        if !LineText.warmedFontSizes.contains(fontSize) {
            FontWarmUpTrace.observer?(surface, fontSize, "warm-up.scheduled")
            Task { @MainActor in LineText.warmUp(fontSize: fontSize, surface: surface) }
        } else {
            FontWarmUpTrace.observer?(surface, fontSize, "surface.cached")
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    isolated deinit {
        if let inlineEscapeMonitor { NSEvent.removeMonitor(inlineEscapeMonitor) }
    }

    // MARK: Public operations

    /// Puts the file's header at the top of the view.
    public func scroll(to file: DiffFileID) {
        guard let model, let index = model.document.files.firstIndex(where: { $0.id == file }) else { return }
        guard scrollView.contentView.bounds.height > 0 else {
            pendingTarget = file
            return
        }
        show(file: index)
    }

    /// Puts a line at the top of the view, expanding its file if it is collapsed.
    public func scroll(to address: DiffLineAddress) {
        flushDeferredWrapping()
        guard let current = model else { return }
        if let index = current.document.files.firstIndex(where: { $0.id == address.file }),
           current.collapsed.contains(index) {
            setCollapsed(false, index: index)
        }
        guard let model, let position = model.position(of: address) else { return }
        hunkCursor = nil
        request = nil
        lineCursor = address
        scrollClip(toY: clamped(model.offset(of: position) - model.metrics.fileHeaderHeight))
    }

    func show(file index: Int) {
        flushDeferredWrapping()
        guard let model else { return }
        let offset = clamped(model.headerTop(index))
        request = (index, offset)
        hunkCursor = nil
        scrollClip(toY: offset)
    }

    /// The index of `visibleFile`.
    var currentFile: Int? {
        request?.file ?? model?.file(atOffset: scrollView.contentView.bounds.minY)
    }

    public func isCollapsed(_ file: DiffFileID) -> Bool {
        guard let model else { return false }
        return model.collapsed.contains { model.document.files[$0].id == file }
    }

    public func setCollapsed(_ collapsed: Bool, file: DiffFileID) {
        guard let model else { return }
        for index in model.document.files.indices where model.document.files[index].id == file {
            setCollapsed(collapsed, index: index)
        }
    }

    /// Scrolls by a distance in points, stopping at the edges.
    package func scroll(by delta: CGPoint) {
        let clip = scrollView.contentView
        let x = min(max(0, clip.bounds.minX + delta.x), max(0, canvas.frame.width - clip.bounds.width))
        clip.scroll(to: NSPoint(x: x, y: clamped(clip.bounds.minY + delta.y)))
        scrollView.reflectScrolledClipView(clip)
    }

    /// The view as it would appear, at `scale` pixels per point.
    package func bitmap(scale: Int) -> NSBitmapImageRep? {
        layoutSubtreeIfNeeded()
        guard let blank = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: Int(bounds.width) * scale, pixelsHigh: Int(bounds.height) * scale,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0),
            let bitmap = blank.retagging(with: .sRGB)
        else { return nil }
        bitmap.size = bounds.size
        effectiveAppearance.performAsCurrentDrawingAppearance {
            cacheDisplay(in: bounds, to: bitmap)
        }
        return bitmap
    }

    // MARK: Layout

    public override func layout() {
        super.layout()
        scrollView.frame = bounds
        updateGeometry()
        if let target = pendingTarget, scrollView.contentView.bounds.height > 0 {
            pendingTarget = nil
            scroll(to: target)
        }
    }

    public override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        redraw()
    }

    public override func viewWillStartLiveResize() {
        super.viewWillStartLiveResize()
        if let model {
            self.model?.holdsViewportWidth = model.hasWrappingFile && model.viewportWidth.isFinite
                && model.viewportWidth < .greatestFiniteMagnitude
        }
    }

    public override func viewDidEndLiveResize() {
        super.viewDidEndLiveResize()
        model?.holdsViewportWidth = false
        updateGeometry()
        flushDeferredWrapping()
    }

    public override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil { canvas.dismissAnnotations(.geometryChanged) }
    }

    private func reload() {
        canvas.displayedFiles.removeAll()
        canvas.dismissAnnotations(.documentChanged)
        canvas.annotations.focused = nil
        let previous = model
        let top = scrollView.contentView.bounds.minY
        let anchor = previous.flatMap { old in
            old.file(atOffset: top).map { (id: old.document.files[$0].id, depth: top - old.fileTop($0)) }
        }
        let collapsedIDs = Set((previous?.collapsed ?? []).compactMap { previous?.document.files[$0].id })

        request = nil
        hunkCursor = nil
        markCursor = nil
        lineCursor = nil
        modeAnchor = nil
        textWidth = 0
        canvas.cache.removeAll()
        canvas.endDrag()
        canvas.endPickDrag()
        canvas.selection = nil
        canvas.resetAccessibility()
        cancelContents()
        canvas.syntax = nil
        contextGaveUp.removeAll()
        cancelMoveDetection()
        guard let document else {
            model = nil
            canvas.words = nil
            visibleFile = nil
            applyMoves(.empty)
            updateGeometry()
            return
        }
        let collapsed = Set(document.files.indices.filter { collapsedIDs.contains(document.files[$0].id) })
        let viewport = scrollView.contentView.bounds.width
        model = DiffLayout(document: document, metrics: DiffMetrics(fontSize: theme.fontSize), mode: mode,
                           collapsed: collapsed, wrapsLines: wrapsLines,
                           viewportWidth: viewport > 1 ? viewport : .greatestFiniteMagnitude,
                           picksLines: picksLines, marks: allMarks,
                           inlineItems: inlineItems,
                           inlineHeights: previous?.inlineHeights ?? [:],
                           inlineNaturalWidths: previous?.inlineNaturalWidths ?? [:])
        canvas.pickedRange = pickedRange
        canvas.syntax = contentStore(for: document)
        let words = ChangedWordStore()
        words.onChange = { [weak self] in self?.canvas.contentArrived(in: $0) }
        canvas.words = words
        if let model { measure(model) }
        onMovesChange?(.empty)
        lastMoveDetectionMS = nil
        lastOverlayApplyMS = nil
        startMovesAfterLayout = showsMoves
        if startMovesAfterLayout {
            // Next turn, after this one has laid out and painted, so first
            // paint does not wait for matching. Keep the flag set until then
            // so `isSettled` stays false.
            DispatchQueue.main.async { [weak self] in
                guard let self, self.startMovesAfterLayout else { return }
                self.startMovesAfterLayout = false
                self.startMoveDetection()
            }
        }
        reposition {
            updateGeometry()
            var offset: CGFloat = 0
            if let anchor, let model, let index = document.files.firstIndex(where: { $0.id == anchor.id }) {
                offset = model.fileTop(index) + anchor.depth
            }
            scrollClip(toY: clamped(offset))
        }
        commentDocumentChanged = commentController != nil
        scheduleInlineMissingReport()
        needsLayout = true
    }

    /// Finds the widest unwrapped line off the main thread, to size horizontal scrolling.
    func measure(_ layout: DiffLayout, shrink: Bool = false) {
        let documents = layout.documents
        let snapshot = layout.document.snapshotID
        let wrappingMarkdown = layout.wrapsLines
        let wrapInfo = layout.wrapsLines ? layout.wrapInfoByFileID : [:]
        measurementGeneration &+= 1
        let generation = measurementGeneration
        measuring = true
        Task { [weak self] in
            let columns = await Task.detached {
                documents.map {
                    DiffLayout.widestLine(in: $0, wrappingMarkdown: wrappingMarkdown, wrapInfo: wrapInfo)
                }.max() ?? 0
            }.value
            guard let self, measurementGeneration == generation,
                  let model, model.document.snapshotID == snapshot else { return }
            measuring = false
            let measured = CGFloat(columns) * model.metrics.advance
            if shrink {
                textWidth = measured
                updateGeometry()
            } else {
                widen(to: measured)
            }
        }
    }

    package func widen(to width: CGFloat) {
        guard width > textWidth else { return }
        textWidth = width
        updateGeometry()
    }

    private func applyTheme() {
        appearance = theme.appearanceName.flatMap(NSAppearance.init(named:))
        canvas.theme = theme
        stickyHeader.theme = theme
        commentController?.style.theme = theme
        if let old = model, old.metrics.font.pointSize != theme.fontSize {
            canvas.cache.removeAll()
            model = old.rebuilt(metrics: DiffMetrics(fontSize: theme.fontSize), mode: old.mode)
            modeAnchor = nil
            textWidth = 0
            if let model { measure(model) }
            updateGeometry()
        }
        redraw()
    }

    private func redraw() {
        needsDisplay = true
        canvas.needsDisplay = true
        stickyHeader.needsDisplay = true
    }

    private var canvasSize: NSSize {
        let clip = scrollView.contentView.bounds.size
        let width = model?.canvasWidth(textWidth: textWidth, viewport: clip.width) ?? clip.width
        return NSSize(width: width, height: max(clip.height, model?.totalHeight ?? 0))
    }

    func updateGeometry() {
        let scrollRestore = applyViewport()
        if canvas.frame.size != canvasSize { canvas.setFrameSize(canvasSize) }
        if let scrollRestore, let model {
            let oldY = scrollView.contentView.bounds.minY
            let wasRepositioning = isRepositioning
            isRepositioning = true
            scrollClip(toY: clamped(model.offset(of: scrollRestore.top, keepingInset: scrollRestore.inset,
                                                coveredHeight: scrollRestore.covered)))
            isRepositioning = wasRepositioning
            let delta = scrollView.contentView.bounds.minY - oldY
            request?.offset += delta
            hunkCursor?.offset += delta
            modeAnchor?.offset += delta
        }
        redraw()
        updateStickyHeader()
        reportVisibleFile()
        requestContents()
    }

    /// Sizes wrapped Markdown to the current clip width. Returns the top row
    /// anchor to restore when heights changed outside a `reposition` block.
    private func applyViewport() -> (top: DiffRowPosition, inset: CGFloat, covered: CGFloat)? {
        guard var model, !model.holdsViewportWidth else { return nil }
        let clip = scrollView.contentView.bounds
        let width = clip.width
        let next = width > 1 ? width : .greatestFiniteMagnitude
        guard abs(next - model.viewportWidth) >= 1 else { return nil }

        let anchor: (top: DiffRowPosition, inset: CGFloat, covered: CGFloat)? = isRepositioning
            ? nil
            : model.position(atOffset: clip.minY + canvas.coveredHeight).map {
                ($0, model.offset(of: $0) - clip.minY, canvas.coveredHeight)
            }
        let deferOffscreen = model.viewportWidth.isFinite && model.fileCount > 1
            && (inLiveResize || (0..<model.fileCount).filter { model.wraps($0) }.count > 1)
        let immediate = deferOffscreen ? visibleWrappingFiles(in: model) : nil
        let rebuilt = model.setViewportWidth(width, immediateFiles: immediate)
        self.model = model
        if rebuilt {
            canvas.cache.removeAll()
            canvas.resetAccessibility()
        }
        if !model.staleWrappingFiles.isEmpty {
            scheduleDeferredWrapFlush()
        } else {
            wrapFlushTask?.cancel()
            wrapFlushTask = nil
        }
        return rebuilt ? anchor : nil
    }

    private func visibleWrappingFiles(in model: DiffLayout) -> Set<Int> {
        let clip = scrollView.contentView.bounds
        let top = clip.minY - clip.height
        let bottom = clip.maxY + clip.height
        guard let first = model.file(atOffset: top), let last = model.file(atOffset: max(top, bottom - 1)) else {
            return []
        }
        var result: Set<Int> = []
        for file in first...max(first, last) where model.wraps(file) {
            result.insert(file)
        }
        return result
    }

    private func scheduleDeferredWrapFlush() {
        wrapFlushTask?.cancel()
        wrapFlushTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(50))
            guard !Task.isCancelled, let self else { return }
            self.wrapFlushTask = nil
            self.flushDeferredWrapping()
        }
    }

    func flushDeferredWrapping(files: Set<Int>? = nil) {
        if files == nil {
            wrapFlushTask?.cancel()
            wrapFlushTask = nil
        }
        guard var model, !model.staleWrappingFiles.isEmpty else { return }
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        guard model.flushWrappingFiles(files) else { return }
        self.model = model
        canvas.cache.removeAll()
        canvas.resetAccessibility()
        reposition {
            if canvas.frame.size != canvasSize { canvas.setFrameSize(canvasSize) }
            if let top, let inset {
                let oldY = scrollView.contentView.bounds.minY
                scrollClip(toY: clamped(model.offset(of: top, keepingInset: inset, coveredHeight: covered)))
                let delta = scrollView.contentView.bounds.minY - oldY
                request?.offset += delta
                hunkCursor?.offset += delta
                modeAnchor?.offset += delta
            }
            redraw()
            updateStickyHeader()
        }
    }

    private func changeWrapsLines() {
        guard var model else { return }
        wrapFlushTask?.cancel()
        wrapFlushTask = nil
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        model.setWrapsLines(wrapsLines)
        canvas.cache.removeAll()
        textWidth = 0
        self.model = model
        canvas.resetAccessibility()
        measure(model)
        reposition {
            updateGeometry()
            if let top, let inset, let current = self.model {
                scrollClip(toY: clamped(current.offset(of: top, keepingInset: inset, coveredHeight: covered)))
            }
        }
    }

    @objc private func clipDidChange() {
        let bounds = scrollView.contentView.bounds
        let movedOrResized = bounds != lastClipBounds
        if bounds.size != lastClipBounds.size {
            canvas.dismissAnnotations(.geometryChanged)
        } else if bounds.origin != lastClipBounds.origin {
            canvas.dismissAnnotations(.scrolled)
        }
        lastClipBounds = bounds
        if movedOrResized, model?.inlineItems.isEmpty == false || !canvas.inlineViews.isEmpty {
            canvas.needsLayout = true
        }
        // Scroll bars that take space resize the clip view as they come and go.
        if canvas.frame.size != canvasSize { updateGeometry() }
        if let model, !model.staleWrappingFiles.isEmpty {
            let visible = visibleWrappingFiles(in: model)
            if !visible.isDisjoint(with: model.staleWrappingFiles) {
                flushDeferredWrapping(files: visible)
            }
        }
        let clip = scrollView.contentView.bounds
        // Pinned content moves with the horizontal offset, so all of it redraws.
        if clip.minX != lastOriginX {
            lastOriginX = clip.minX
            canvas.needsDisplay = true
        }
        updateStickyHeader()
        reportVisibleFile()
        requestContents()
        NSAccessibility.post(element: canvas, notification: .layoutChanged)
    }

    package func clamped(_ y: CGFloat) -> CGFloat {
        min(max(0, y), max(0, canvas.frame.height - scrollView.contentView.bounds.height))
    }

    package func scrollClip(toY y: CGFloat) {
        let clip = scrollView.contentView
        clip.scroll(to: NSPoint(x: clip.bounds.minX, y: y))
        scrollView.reflectScrolledClipView(clip)
        updateStickyHeader()
        reportVisibleFile()
    }

    func updateStickyHeader() {
        let clip = scrollView.contentView.bounds
        // Shown once the real header has started to leave the top.
        guard let model, let file = model.file(atOffset: clip.minY), clip.minY > model.headerTop(file) else {
            stickyHeader.isHidden = true
            stickyHeader.file = nil
            canvas.coveredHeight = 0
            return
        }
        let height = model.metrics.fileHeaderHeight
        // The next file pushes it out of the way.
        let y = file + 1 < model.fileCount ? min(0, model.fileTop(file + 1) - clip.minY - height) : 0
        stickyHeader.frame = NSRect(x: 0, y: y, width: clip.width, height: height)
        stickyHeader.file = file
        stickyHeader.isHidden = false
        stickyHeader.needsDisplay = true
        canvas.coveredHeight = max(0, y + height)
    }

    /// Changes content and offset together, then reports the file left at the top.
    func reposition(_ change: () -> Void) {
        isRepositioning = true
        change()
        isRepositioning = false
        reportVisibleFile()
        requestContents()
    }

    private func reportVisibleFile() {
        guard !isRepositioning else { return }
        let top = scrollView.contentView.bounds.minY
        if let request, abs(request.offset - top) > 0.5 { self.request = nil }
        guard let model, let index = currentFile else { return }
        let file = model.document.files[index].id
        guard file != visibleFile else { return }
        visibleFile = file
        onVisibleFileChange?(file)
    }

    // MARK: Moves

    private func updateMoveDisplay() {
        if showsMoves {
            startMoveDetection()
        } else {
            cancelMoveDetection()
            applyMoves(.empty)
        }
    }

    private func cancelMoveDetection() {
        moveGeneration += 1
        moveDetectionPending = false
        startMovesAfterLayout = false
        moveDetectionTask?.cancel()
        moveDetectionTask = nil
    }

    /// Finds moves off the main thread after the first frame is on screen.
    func startMoveDetection() {
        cancelMoveDetection()
        guard showsMoves, let model else {
            applyMoves(.empty)
            return
        }
        let generation = moveGeneration
        let sources = model.moveSources
        moveDetectionPending = true
        let detection = Task.detached(priority: .utility) {
            DiffMoveDetection.detect(
                sources: sources,
                deadline: .now + DiffMoveDetection.defaultTimeBudget
            )
        }
        moveDetectionTask = detection
        Task { [weak self] in
            let detectStart = ContinuousClock.now
            let moves = await detection.value
            let detectionMS = (ContinuousClock.now - detectStart) / .milliseconds(1)
            guard let self, self.moveGeneration == generation else { return }
            self.moveDetectionPending = false
            self.lastMoveDetectionMS = detectionMS
            let applyStart = ContinuousClock.now
            self.applyMoves(self.showsMoves ? moves : .empty)
            self.lastOverlayApplyMS = (ContinuousClock.now - applyStart) / .milliseconds(1)
        }
    }

    private func applyMoves(_ moves: DiffMoves) {
        guard var model else {
            onMovesChange?(moves)
            return
        }
        guard model.moves != moves else {
            onMovesChange?(moves)
            return
        }
        let oldHeight = model.totalHeight
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        model.setMoves(moves)
        self.model = model
        onMovesChange?(moves)
        if model.totalHeight != oldHeight {
            canvas.cache.removeAll()
            reposition {
                updateGeometry()
                if let top, let inset, let current = self.model {
                    scrollClip(toY: clamped(current.offset(of: top, keepingInset: inset, coveredHeight: covered)))
                }
            }
        } else {
            canvas.needsDisplay = true
            stickyHeader.needsDisplay = true
        }
        canvas.resetAccessibility()
    }

    func rebuildDecorations() {
        guard let old = model else { return }
        let clip = scrollView.contentView.bounds
        let top = old.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { old.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        let rebuilt = old.rebuilt(metrics: old.metrics, mode: old.mode,
                                  picksLines: picksLines, marks: allMarks)
        model = rebuilt
        canvas.cache.removeAll()
        canvas.resetAccessibility()
        reposition {
            updateGeometry()
            if let top, let inset {
                scrollClip(toY: clamped(rebuilt.offset(of: top, keepingInset: inset, coveredHeight: covered)))
            }
        }
    }

    func commitPickedRange(_ range: DiffLineRange?) {
        isCommittingPick = true
        pickedRange = range
        isCommittingPick = false
        commentController?.pickChanged(focus: false)
        onPickedRangeChange?(range)
        onPickedLinesChange?(range.flatMap { pickedLines(for: $0) })
    }

    /// Resolves the picked endpoints to their exact text and hunk identity.
    /// Revealed context lines are read from the file's expansion contents and
    /// attributed to the following hunk (or the last hunk for trailing context).
    public func pickedLines(for range: DiffLineRange) -> DiffPickedLines? {
        guard let model,
              let fileIndex = model.document.files.firstIndex(where: { $0.id == range.file })
        else { return nil }
        let file = model.diffFile(at: fileIndex)
        let source = model.source(ofFile: fileIndex)
        func hunkID(forGap gap: Int) -> DiffHunkID? {
            guard !file.hunks.isEmpty else { return nil }
            let index = file.hunks.indices.contains(gap) ? gap : file.hunks.count - 1
            return file.hunks[index].id
        }
        func found(_ number: Int) -> (text: String, hunkID: DiffHunkID?, gap: Int?)? {
            for hunk in file.hunks {
                for line in hunk.lines {
                    if line.address(in: file.id, side: range.side)?.lineNumber == number {
                        let text = String(decoding: source.document.bytes[line.byteRange], as: UTF8.self)
                        return (text, hunk.id, nil)
                    }
                }
            }
            if let row = model.row(side: range.side, lineNumber: number, inFile: fileIndex),
               case let .expandedContext(gap, offset) = model[DiffRowPosition(file: fileIndex, row: row)],
               let expansion = model.expansion(ofFile: fileIndex),
               expansion.gaps.indices.contains(gap),
               let contents = expansion.contents {
                let text = String(decoding: contents.bytes(in: expansion.gaps[gap], offset: offset), as: UTF8.self)
                return (text, nil, gap)
            }
            return nil
        }
        guard let first = found(range.firstLine), let last = found(range.lastLine),
              let hunkID = first.hunkID ?? last.hunkID
                  ?? first.gap.flatMap(hunkID(forGap:)) ?? last.gap.flatMap(hunkID(forGap:))
        else { return nil }
        return DiffPickedLines(range: range, firstText: first.text, lastText: last.text, hunkID: hunkID)
    }

    // MARK: Collapsing

    private func toggle(file index: Int) {
        guard let model else { return }
        setCollapsed(!model.collapsed.contains(index), index: index)
    }

    private func setCollapsed(_ collapsed: Bool, index: Int) {
        guard var model, model.collapsed.contains(index) != collapsed else { return }
        // A header that has scrolled away was clicked in its sticky copy, or
        // collapsed by the host: bring the file to the top.
        let top = scrollView.contentView.bounds.minY
        let headerScrolledAway = model.file(atOffset: top) == index && top > model.headerTop(index)
        model.setCollapsed(collapsed, file: index)
        canvas.cache.removeAll()
        hunkCursor = nil
        modeAnchor = nil
        self.model = model
        canvas.resetAccessibility()
        reposition {
            updateGeometry()
            if headerScrolledAway { scrollClip(toY: clamped(model.headerTop(index))) }
        }
    }

    // MARK: Hidden context

    /// Rebuilds one file's rows and keeps the line under the sticky header, and
    /// the selection, where they were.
    ///
    /// When `isBackgroundContextUpdate` is true and `file` is given, only that
    /// file's cached lines are dropped (unless `numberDigits` changed), and
    /// annotations are dismissed and accessibility elements are reset only when
    /// that file sits in or above the visible area.
    func mutateLayoutKeepingPlace(
        file: Int? = nil,
        isBackgroundContextUpdate: Bool = false,
        _ change: (inout DiffLayout) -> Void
    ) {
        guard var model else { return }
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        let topAnchor = top.map { model.anchor(of: $0) }
        let selection = canvas.selection
        let cursor = hunkCursor
        let cursorWasCurrent = cursor.map {
            abs($0.offset - clip.minY) <= 2
                || ($0.row.row < model.rowCount(inFile: $0.row.file)
                    && abs(model.offset(of: $0.row) - model.metrics.fileHeaderHeight - clip.minY) <= 2)
        } ?? false
        let hunkAnchor = cursor.map { model.anchor(of: $0.row) }
        let dragOrigin = canvas.drag?.origin
        let previous = model
        change(&model)
        let digitsChanged = model.numberDigits != previous.numberDigits
        let affectsVisibleArea: Bool
        if let file, !digitsChanged {
            affectsVisibleArea = file < previous.fileCount && previous.fileTop(file) < clip.maxY
        } else {
            affectsVisibleArea = true
        }
        if let file, !digitsChanged {
            canvas.cache.removeLines(inFile: file)
        } else {
            canvas.cache.removeAll()
        }
        if isBackgroundContextUpdate && !affectsVisibleArea {
            suppressAnnotationDismissal = true
            self.model = model
            suppressAnnotationDismissal = false
        } else {
            self.model = model
        }
        if let selection { canvas.selection = previous.remapped(selection, onto: model) }
        if var drag = canvas.drag, let origin = dragOrigin,
           let remapped = previous.remapped(origin, onto: model) {
            drag.origin = remapped
            canvas.drag = drag
        }
        if let file, !digitsChanged {
            canvas.resetAccessibility(inFile: file, notify: affectsVisibleArea || !isBackgroundContextUpdate)
        } else {
            canvas.resetAccessibility()
        }
        reposition {
            updateGeometry()
            guard let topAnchor, let inset, let current = self.model,
                  let position = current.position(of: topAnchor) else { return }
            scrollClip(toY: clamped(current.offset(of: position, keepingInset: inset, coveredHeight: covered)))
            let newTop = scrollView.contentView.bounds.minY
            let delta = newTop - clip.minY
            request?.offset += delta
            if let hunkAnchor, let mapped = current.position(of: hunkAnchor), let cursor {
                hunkCursor = (mapped, cursorWasCurrent ? newTop : cursor.offset + delta)
            } else if cursorWasCurrent, case .hunkHeader = current[position] {
                hunkCursor = (position, newTop)
            } else if let cursor {
                hunkCursor = (cursor.row, cursor.offset + delta)
            }
            modeAnchor?.offset += delta
        }
        stickyHeader.needsDisplay = true
        scheduleInlineMissingReport()
    }

    /// Records wrap offsets for `file` without rebuilding heights, dropping
    /// other files' caches, resetting accessibility, or dismissing annotations.
    /// Colour arrival then repaints that file only.
    func storeWrapInfoWithoutLayoutChange(_ info: DiffLayout.FileWrapInfo?, ofFile file: Int) {
        guard var model else { return }
        _ = model.setWrapInfo(info, ofFile: file)
        suppressAnnotationDismissal = true
        self.model = model
        suppressAnnotationDismissal = false
    }

    @discardableResult
    package func expandContext(_ amount: DiffContextExpand, file: Int, gap: Int) -> Bool {
        guard model?.expansion(ofFile: file) != nil else { return false }
        mutateLayoutKeepingPlace(file: file) { $0.expandContext(amount, file: file, gap: gap) }
        return true
    }

    /// Opens the syntax windows a file's header offers.
    @discardableResult
    package func showCodeContext(file: Int) -> Bool {
        guard model?.headerNote(ofFile: file) == .showCodeContext else { return false }
        mutateLayoutKeepingPlace(file: file) { $0.showCodeContext(file: file) }
        return true
    }

    /// What the header's context control does.
    package func toggleExtraContext(file: Int) {
        if !showCodeContext(file: file) { resetContext(file: file) }
    }

    @discardableResult
    package func resetContext(file: Int) -> Bool {
        guard model?.expansion(ofFile: file)?.isExpanded == true else { return false }
        mutateLayoutKeepingPlace(file: file) { $0.resetContext(file: file) }
        return true
    }

    /// Opens every remaining gap in every file. Used by the demo capture flags.
    package func expandEveryGap(_ amount: DiffContextExpand) {
        guard let model else { return }
        mutateLayoutKeepingPlace { layout in
            for file in 0..<model.fileCount {
                guard let expansion = layout.expansion(ofFile: file) else { continue }
                for gap in expansion.gaps.indices where expansion.gaps[gap].count > 0 {
                    layout.expandContext(amount, file: file, gap: gap)
                }
            }
        }
    }
}
