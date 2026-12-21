import AppKit
import DiffModel

/// A scrolling diff, unified or side by side. Markdown files wrap inside their
/// column by default; other files do not wrap, and the gutter stays put while
/// their code scrolls sideways. Clicking a file header collapses or expands
/// the file. Source text can be selected with the mouse or keyboard and copied,
/// from one column at a time when side by side. `]` and `[` go to the next and
/// previous file, `n` and `p` to the next and previous hunk.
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

    /// Called when a different file reaches the top of the view.
    public var onVisibleFileChange: ((DiffFileID) -> Void)?

    /// When false, moved lines keep ordinary added/removed styling. Changing it
    /// restyles the current document; it does not reopen it.
    public var showsMoves = true {
        didSet {
            if showsMoves != oldValue { updateMoveDisplay() }
        }
    }

    /// Soft-wraps `.md` / `.markdown` files inside the column. Other files never
    /// wrap. Default on; turning it off restores sideways scrolling for Markdown.
    public var wrapsLines = true {
        didSet {
            if wrapsLines != oldValue { changeWrapsLines() }
        }
    }

    /// Called when the move overlay is applied or cleared.
    public var onMovesChange: ((DiffMoves) -> Void)?

    /// The overlay currently shown. Empty while detection is still running or
    /// when `showsMoves` is false.
    public var moves: DiffMoves { model?.moves ?? .empty }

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
        }
    }
    /// Kept while the offset stays put, so a file too near the end to reach the
    /// top still counts as visible after it is asked for.
    var request: (file: Int, offset: CGFloat)?
    /// The hunk last gone to, while the view stays where that put it.
    var hunkCursor: (row: DiffRowPosition, offset: CGFloat)?
    /// What the last mode switch kept at the top.
    var modeAnchor: DiffTopAnchor?
    /// Where `copy` writes.
    package var pasteboard = NSPasteboard.general
    /// A scroll asked for before the view had a size.
    private var pendingTarget: DiffFileID?
    /// The widest text seen, which sizes horizontal scrolling.
    private var textWidth: CGFloat = 0
    private var lastOriginX: CGFloat = 0
    private var measuring = false
    /// Set while the content has changed but the offset is not yet where it
    /// belongs, so no file is reported for it.
    private(set) var isRepositioning = false

    /// Drops a stale overlay when the document or the option changes.
    private var moveGeneration = 0
    /// The off-main-thread match currently running, cancelled when replaced.
    private var moveDetectionTask: Task<DiffMoves, Never>?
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
        !measuring && !moveDetectionPending && !startMovesAfterLayout
            && canvas.words?.isIdle != false && canvas.syntax?.isIdle != false
    }

    /// Stops contents fetches for this document. Called when SwiftUI removes
    /// the view, and when a new snapshot replaces the document.
    public func cancelContents() {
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
        canvas.onMouseDown = { [weak self] in
            guard let self else { return }
            window?.makeFirstResponder(self)
        }
        stickyHeader.onClick = { [weak self] in self?.toggle(file: $0) }
        stickyHeader.onClickSourceFile = { [weak self] in self?.scroll(to: $0) }
        canvas.onWiderContent = { [weak self] width in
            // Resizing during a draw is not allowed.
            Task { self?.widen(to: width) }
        }

        let clip = scrollView.contentView
        clip.postsBoundsChangedNotifications = true
        clip.postsFrameChangedNotifications = true
        for name in [NSView.boundsDidChangeNotification, NSView.frameDidChangeNotification] {
            NotificationCenter.default.addObserver(self, selector: #selector(clipDidChange), name: name, object: clip)
        }
        applyTheme()

        let fontSize = theme.fontSize
        Task.detached(priority: .userInitiated) { LineText.warmUp(fontSize: fontSize) }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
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
        guard let current = model else { return }
        if let index = current.document.files.firstIndex(where: { $0.id == address.file }),
           current.collapsed.contains(index) {
            setCollapsed(false, index: index)
        }
        guard let model, let position = model.position(of: address) else { return }
        hunkCursor = nil
        request = nil
        scrollClip(toY: clamped(model.offset(of: position) - model.metrics.fileHeaderHeight))
    }

    func show(file index: Int) {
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

    private func reload() {
        let previous = model
        let top = scrollView.contentView.bounds.minY
        let anchor = previous.flatMap { old in
            old.file(atOffset: top).map { (id: old.document.files[$0].id, depth: top - old.fileTop($0)) }
        }
        let collapsedIDs = Set((previous?.collapsed ?? []).compactMap { previous?.document.files[$0].id })

        request = nil
        hunkCursor = nil
        modeAnchor = nil
        textWidth = 0
        canvas.cache.removeAll()
        canvas.endDrag()
        canvas.selection = nil
        canvas.resetAccessibility()
        cancelContents()
        canvas.syntax = nil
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
                           viewportWidth: viewport > 1 ? viewport : .greatestFiniteMagnitude)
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
        needsLayout = true
    }

    /// Finds the widest line off the main thread, to size horizontal scrolling.
    private func measure(_ layout: DiffLayout) {
        let documents = layout.documents
        let snapshot = layout.document.snapshotID
        let wrappingMarkdown = layout.wrapsLines
        measuring = true
        Task { [weak self] in
            let columns = await Task.detached {
                documents.map { DiffLayout.widestLine(in: $0, wrappingMarkdown: wrappingMarkdown) }.max() ?? 0
            }.value
            guard let self, let model, model.document.snapshotID == snapshot else { return }
            measuring = false
            widen(to: CGFloat(columns) * model.metrics.advance)
        }
    }

    func widen(to width: CGFloat) {
        guard width > textWidth else { return }
        textWidth = width
        updateGeometry()
    }

    private func applyTheme() {
        appearance = theme.appearanceName.flatMap(NSAppearance.init(named:))
        canvas.theme = theme
        stickyHeader.theme = theme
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
        applyViewport()
        if canvas.frame.size != canvasSize { canvas.setFrameSize(canvasSize) }
        redraw()
        updateStickyHeader()
        reportVisibleFile()
        requestContents()
    }

    /// Sizes wrapped Markdown to the current clip width.
    private func applyViewport() {
        guard var model else { return }
        let width = scrollView.contentView.bounds.width
        guard model.setViewportWidth(width) else { return }
        canvas.cache.removeAll()
        self.model = model
    }

    private func changeWrapsLines() {
        guard var model else { return }
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        model.setWrapsLines(wrapsLines)
        canvas.cache.removeAll()
        textWidth = 0
        self.model = model
        canvas.resetAccessibility()
        measure(model)
        reposition {
            updateGeometry()
            if let top, let inset {
                scrollClip(toY: clamped(model.offset(of: top) - inset))
            }
        }
    }

    @objc private func clipDidChange() {
        // Scroll bars that take space resize the clip view as they come and go.
        if canvas.frame.size != canvasSize { updateGeometry() }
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

    func clamped(_ y: CGFloat) -> CGFloat {
        min(max(0, y), max(0, canvas.frame.height - scrollView.contentView.bounds.height))
    }

    func scrollClip(toY y: CGFloat) {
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
        model.setMoves(moves)
        self.model = model
        onMovesChange?(moves)
        canvas.needsDisplay = true
        stickyHeader.needsDisplay = true
        canvas.resetAccessibility()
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
}
