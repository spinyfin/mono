import AppKit
import DiffModel

package struct DiffContextHit {
    package let frame: CGRect
    package let file: Int
    package let gap: Int
    package let amount: DiffContextExpand
}

/// The document view: as tall as the whole diff, drawing only the rows that
/// meet the rectangle it is asked for.
@MainActor
package final class DiffCanvasView: NSView {
    var theme = DiffTheme.system
    var layoutModel: DiffLayout? {
        didSet {
            if layoutModel?.picksLines != oldValue?.picksLines { updateTrackingAreas() }
        }
    }
    var words: ChangedWordStore?
    var syntax: SyntaxStore?
    let cache = LineCache()
    package var selection: DiffSelection? {
        didSet {
            goalX = nil
            if selection != oldValue { needsDisplay = true }
        }
    }
    /// The column that moving up and down aims for.
    var goalX: CGFloat?
    var drag: DiffDrag?
    /// How much of the top of the view the sticky header hides.
    package var coveredHeight: CGFloat = 0
    var accessibilityElements: [DiffRowPosition: NSAccessibilityElement] = [:]
    var annotations = DiffAnnotationState()
    var annotationTracking: NSTrackingArea?
    var onAnnotationEvent: ((DiffAnnotationEvent) -> Void)?
    /// Scrolls to a mark and activates it, for VoiceOver.
    var onPerformAnnotation: ((DiffMark) -> Bool)?
    var onMouseDown: (() -> Void)?
    var onClickHeader: ((Int) -> Void)?
    var onClickMoveLabel: ((DiffLineAddress) -> Void)?
    var onClickSourceFile: ((DiffFileID) -> Void)?
    var onClickContext: ((DiffContextHit) -> Void)?
    var onToggleContext: ((Int) -> Void)?
    package var onPickRange: ((DiffLineRange?) -> Void)?
    /// The mouse was released after picking lines with it.
    var onPickDragEnd: (() -> Void)?
    var isPickDragging: Bool { pickDrag != nil }
    package var onMarkClick: ((DiffLineMark) -> Void)?
    package var onMarkNavigate: ((Bool) -> Void)?
    package var pickedRange: DiffLineRange? {
        didSet {
            if pickedRange != oldValue {
                if pickedRange == nil { pickAnchor = nil }
                refreshPickedAccessibility()
                needsDisplay = true
            }
        }
    }
    /// The line where the current pick began, kept separate from the ordered range.
    var pickAnchor: DiffLineAddress?
    var onLineCursorChange: ((DiffLineAddress) -> Void)?
    var lineCursor: DiffLineAddress? {
        didSet {
            guard lineCursor != oldValue else { return }
            needsDisplay = true
            guard let address = lineCursor, let layoutModel, layoutModel.picksLines,
                  let row = layoutModel.position(of: address) else { return }
            let description = "\(address.side == .old ? "Old" : "New") side, "
                + layoutModel.spokenDescription(of: row, pickedRange: pickedRange)
            NSAccessibility.post(element: self, notification: .announcementRequested,
                                 userInfo: [.announcement: description, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
        }
    }
    private var hover: (row: DiffRowPosition, side: DiffSide?)? {
        didSet {
            if hover?.row != oldValue?.row || hover?.side != oldValue?.side { needsDisplay = true }
        }
    }
    var pickDrag: (anchor: DiffLineAddress, side: DiffSide, event: NSEvent?, timer: Timer?)?
    /// Reports a drawn line that reaches further right than the view does.
    var onWiderContent: ((CGFloat) -> Void)?
    /// Move labels painted in the last draw, in canvas coordinates.
    private var moveLabels: [(frame: CGRect, destination: DiffLineAddress)] = []
    /// Hits from the last draw, so tests can click a label.
    package var moveLabelHits: [(frame: CGRect, destination: DiffLineAddress)] { moveLabels }
    private var sourceLabels: [(frame: CGRect, source: DiffFileID)] = []
    package var sourceLabelHits: [(frame: CGRect, source: DiffFileID)] { sourceLabels }
    private var contextHits: [DiffContextHit] = []
    package var contextGapHits: [DiffContextHit] { contextHits }
    private var contextToggleHits: [(frame: CGRect, file: Int)] = []
    private var addButtons: [GutterHit<DiffLineAddress>] = []
    package var addButtonHits: [GutterHit<DiffLineAddress>] { addButtons }
    private var markHits: [GutterHit<DiffLineMark>] = []
    package var gutterMarkHits: [GutterHit<DiffLineMark>] { markHits }

    /// Rows painted by the last draw, so tests can bound the work.
    package private(set) var paintedRows = 0
    package var cachedLines: Int { cache.count }
    /// Lines laid out so far, so tests and the benchmark can bound each step.
    package var laidOutLines: Int { cache.misses }
    /// The area changed words or colour have arrived for since it was last
    /// taken.
    private var arrivedArea = CGRect.null

    /// Redraws only the rows that were drawn without what has now arrived, so
    /// that a scroll step costs what it exposes and not the whole viewport again.
    func contentArrived(in area: CGRect) {
        arrivedArea = arrivedArea.union(area)
        setNeedsDisplay(area)
    }

    /// A view that is never presented has to draw this itself to count its cost.
    package func takeArrivedArea() -> CGRect {
        defer { arrivedArea = .null }
        return arrivedArea
    }

    package override var isFlipped: Bool { true }
    package override var isOpaque: Bool { true }

    package var displayedFiles: Set<Int> = []
    /// Host content descriptions by stable identifier.
    var inlineDescriptors: [String: DiffInlineContent] = [:]
    /// Hosted views, kept after they leave the screen so editing state is not
    /// thrown away. `layout()` positions them and hides only what has no row.
    var inlineViews: [String: DiffInlineContentHostView] = [:]
    var inlineMeasured: [String: (height: CGFloat, natural: CGFloat)] = [:]
    var onInlineMeasurements: (([DiffInlineMeasurement]) -> Void)?
    /// A hosted view changed size and asked for a layout pass.
    package var inlineLayoutPending = false

    package override func draw(_ dirtyRect: NSRect) {
        paintedRows = 0
        // A partial redraw would otherwise drop labels that are still on screen.
        moveLabels.removeAll { $0.frame.intersects(dirtyRect) }
        sourceLabels.removeAll { $0.frame.intersects(dirtyRect) }
        contextHits.removeAll { $0.frame.intersects(dirtyRect) }
        contextToggleHits.removeAll { $0.frame.intersects(dirtyRect) }
        addButtons.removeAll { $0.frame.intersects(dirtyRect) }
        markHits.removeAll { $0.frame.intersects(dirtyRect) }
        guard let context = NSGraphicsContext.current?.cgContext else { return }
        context.setFillColor(theme.background.cgColor)
        context.fill(dirtyRect)
        guard let layoutModel else { return }

        let visible = enclosingScrollView?.documentVisibleRect ?? bounds
        let painter = RowPainter(layout: layoutModel, theme: theme, context: context, visible: visible)
        var widest: CGFloat = 0
        var next = layoutModel.position(atOffset: max(0, dirtyRect.minY))
        while let position = next {
            let row = CGRect(x: bounds.minX, y: layoutModel.offset(of: position),
                             width: bounds.width, height: layoutModel.height(of: position))
            if row.minY >= dirtyRect.maxY { break }
            if row.intersects(visible) { displayedFiles.insert(position.file) }
            widest = max(widest, paint(position, row: row, with: painter, in: layoutModel))
            paintedRows += 1
            next = layoutModel.position(after: position)
        }
        // One viewport of overscan above and below.
        let keep = visible.insetBy(dx: 0, dy: -visible.height)
        moveLabels.removeAll { !$0.frame.intersects(keep) }
        sourceLabels.removeAll { !$0.frame.intersects(keep) }
        contextHits.removeAll { !$0.frame.intersects(keep) }
        contextToggleHits.removeAll { !$0.frame.intersects(keep) }
        addButtons.removeAll { !$0.frame.intersects(keep) }
        markHits.removeAll { !$0.frame.intersects(keep) }
        cache.prune(keeping: (visible.minY - visible.height)...(visible.maxY + visible.height))
        if layoutModel.canvasWidth(textWidth: widest, viewport: visible.width) > bounds.width {
            onWiderContent?(widest)
        }
    }

    /// Returns how wide the row's widest text is.
    private func paint(_ position: DiffRowPosition, row: CGRect, with painter: RowPainter,
                       in layout: DiffLayout) -> CGFloat {
        switch layout[position] {
        case .fileHeader:
            let header = painter.drawFileHeader(file: position.file, in: row)
            if let hit = header.source {
                sourceLabels.append((hit.frame, hit.source))
            }
            if let toggle = header.contextToggle {
                contextToggleHits.append((toggle, position.file))
            }
        case .notice:
            painter.drawNotice(DiffLayout.notice(for: layout.diffFile(at: position.file)), in: row)
        case let .hunkHeader(hunk):
            painter.drawHunkHeader(layout.hunkTitle(file: position.file, hunk: hunk), in: row)
        case let .contextGap(gap):
            contextHits.append(contentsOf: painter.drawContextGap(file: position.file, gap: gap, in: row))
        case let .expandedContext(gap, offset):
            return paintExpanded(gap: gap, offset: offset, at: position, row: row, with: painter, in: layout)
        case .inlineContent:
            // Host views are subviews, placed in `layout()`. The canvas only
            // keeps the area behind them clean.
            return 0
        case let .lines(hunk, old, new):
            let lines = layout.diffFile(at: position.file).hunks[hunk].lines
            let columns = layout.columns(inWidth: painter.visible.width, file: position.file)
            var widest: CGFloat = 0
            for column in columns {
                guard let index = DiffLayout.lineIndex(on: column.side, old: old, new: new) else {
                    painter.drawFiller(column, in: row)
                    continue
                }
                let line = lines[index]
                let side = column.side ?? (line.kind == .deletion ? .old : .new)
                let address = line.address(in: layout.diffFile(at: position.file).id, side: side)
                let moved = address.map { layout.moves.isMoved($0) } ?? false
                let moveLabel = address.flatMap { layout.moves.blockStarting(at: $0)?.label(from: side) }
                let words = line.kind == .context || moved ? []
                    : words?.ranges(file: position.file, hunk: hunk,
                                    source: layout.source(ofFile: position.file), drawing: row)[index] ?? []
                let (decorations, addAddress): (GutterDecorations, DiffLineAddress?)
                if layout.picksLines || !layout.marks.isEmpty {
                    (decorations, addAddress) = self.decorations(
                        for: line, at: position, column: column,
                        fileID: layout.diffFile(at: position.file).id, in: layout)
                } else {
                    decorations = GutterDecorations()
                    addAddress = nil
                }
                let painted = paint(line, at: position, in: column, words: words, moved: moved,
                                    moveLabel: moveLabel, decorations: decorations, row: row,
                                    with: painter, in: layout)
                if let frame = painted.label, let destination = address.flatMap({ layout.moves.partner(of: $0) }) {
                    moveLabels.append((frame, destination))
                }
                if let frame = painted.decorations.addButton, let addAddress {
                    addButtons.append(GutterHit(frame: frame, value: addAddress))
                }
                markHits.append(contentsOf: painted.decorations.marks)
                widest = max(widest, painted.width)
            }
            if columns.count > 1 { painter.drawDivider(before: columns[1], in: row) }
            return widest
        }
        return 0
    }

    private func paintExpanded(gap: Int, offset: Int, at position: DiffRowPosition, row: CGRect,
                               with painter: RowPainter, in layout: DiffLayout) -> CGFloat {
        guard let expansion = layout.expansion(ofFile: position.file),
              expansion.gaps.indices.contains(gap),
              let contents = expansion.contents else { return 0 }
        let line = contents.line(in: expansion.gaps[gap], offset: offset)
        let fileID = layout.diffFile(at: position.file).id
        let columns = layout.columns(inWidth: painter.visible.width, file: position.file)
        var widest: CGFloat = 0
        for column in columns {
            let (decorations, addAddress): (GutterDecorations, DiffLineAddress?)
            if layout.picksLines || !layout.marks.isEmpty {
                (decorations, addAddress) = self.decorations(
                    for: line, at: position, column: column, fileID: fileID, in: layout)
            } else {
                decorations = GutterDecorations()
                addAddress = nil
            }
            let painted = paint(line, at: position, in: column, words: [], moved: false, moveLabel: nil,
                                decorations: decorations, row: row, with: painter, in: layout)
            if let frame = painted.decorations.addButton, let addAddress {
                addButtons.append(GutterHit(frame: frame, value: addAddress))
            }
            markHits.append(contentsOf: painted.decorations.marks)
            widest = max(widest, painted.width)
        }
        if columns.count > 1 { painter.drawDivider(before: columns[1], in: row) }
        return widest
    }

    private func paint(_ line: DiffLine, at position: DiffRowPosition, in column: DiffColumn, words: [Range<Int>],
                       moved: Bool, moveLabel: String?, decorations: GutterDecorations,
                       row: CGRect, with painter: RowPainter,
                       in layout: DiffLayout) -> (width: CGFloat, label: CGRect?, decorations: DrawnGutterDecorations) {
        let laidOut = laidOutLine(line, at: position, side: column.side, in: layout)
        var selected: (range: Range<Int>, continues: Bool)?
        if let selection, selection.side == column.side,
           selection.start.row <= position, position <= selection.end.row {
            // A cut line runs on past what is shown, so whatever is selected to
            // its end reaches past it too. Not worth decoding to measure.
            let length = laidOut.text.isTruncated ? Int.max : laidOut.text.string.utf16.count
            selected = selection.span(at: position, length: length)
        }
        let marks = annotations.indices(of: line, in: layout.diffFile(at: position.file).id, column: column.side)
            .map { (range: annotations.items[$0].range, focused: annotations.focused == $0) }
        return painter.drawCode(line, laidOut, words: words, selected: selected, moved: moved,
                                moveLabel: moveLabel, marks: marks, decorations: decorations,
                                in: column, of: row)
    }

    private func decorations(for line: DiffLine, at position: DiffRowPosition, column: DiffColumn,
                             fileID: DiffFileID, in layout: DiffLayout)
        -> (decorations: GutterDecorations, addAddress: DiffLineAddress?) {
        let naturalSide: DiffSide = line.kind == .deletion ? .old : .new
        let addAddress = line.address(in: fileID, side: column.side ?? naturalSide)
        var marks: [DiffLineMark] = []
        if let side = column.side {
            if let address = line.address(in: fileID, side: side) {
                marks = layout.marks(at: address)
            }
        } else {
            for side in [DiffSide.old, .new] {
                if let address = line.address(in: fileID, side: side) {
                    marks.append(contentsOf: layout.marks(at: address))
                }
            }
        }
        let picked: Bool
        if let range = pickedRange, layout.picksLines {
            if let side = column.side {
                picked = line.address(in: fileID, side: side).map(range.contains) ?? false
            } else {
                picked = [DiffSide.old, .new].contains { side in
                    line.address(in: fileID, side: side).map(range.contains) ?? false
                }
            }
        } else {
            picked = false
        }
        let showsAdd = layout.picksLines && hover?.row == position && hover?.side == column.side
            && addAddress != nil
        let cursor = layout.picksLines && lineCursor.map { address in
            (column.side == nil || column.side == address.side)
                && line.address(in: fileID, side: address.side) == address
        } == true
        return (GutterDecorations(showsAddButton: showsAdd, marks: marks, picked: picked,
                                  cursorSide: cursor ? lineCursor?.side : nil), addAddress)
    }

    /// The line as drawn and hit-tested, in whatever colour is known for it.
    func laidOutLine(_ line: DiffLine, at position: DiffRowPosition, side: DiffSide?,
                     in layout: DiffLayout) -> LaidOutLine {
        let lineWrapOffset = layout.wrapOffset(for: line, side: side, inFile: position.file)
        let wrapWidth = lineWrapOffset != nil
            ? layout.wrapWidth(layout.column(side, inWidth: visibleArea.width, file: position.file))
            : nil
        return cache.line(at: position, side: side, top: layout.offset(of: position), metrics: layout.metrics,
                          wrapWidth: wrapWidth, wrapOffset: lineWrapOffset,
                          bytes: {
                              layout.bytes(at: position, side: side) ?? layout.bytes(of: line, inFile: position.file)
                          },
                          spans: { syntax?.spans(for: line, inFile: position.file) ?? [] })
    }

    /// Toggles the file whose header is at `point`, or expands a gap control.
    package func click(at point: CGPoint) {
        if let destination = moveLabels.first(where: { $0.frame.contains(point) })?.destination {
            onClickMoveLabel?(destination)
            return
        }
        if let source = sourceLabels.first(where: { $0.frame.contains(point) })?.source {
            onClickSourceFile?(source)
            return
        }
        if let hit = contextHits.first(where: { $0.frame.contains(point) }) {
            onClickContext?(hit)
            return
        }
        if let toggle = contextToggleHits.first(where: { $0.frame.contains(point) }) {
            onToggleContext?(toggle.file)
            return
        }
        if let file = layoutModel?.headerFile(atOffset: point.y) { onClickHeader?(file) }
    }

    package override func mouseDown(with event: NSEvent) {
        onMouseDown?()
        endDrag()
        endPickDrag()
        let point = convert(event.locationInWindow, from: nil)
        if let mark = markHits.first(where: { $0.frame.contains(point) })?.value {
            onMarkClick?(mark)
        } else if let add = addButtons.first(where: { $0.frame.contains(point) })?.value {
            beginPick(at: add, extending: event.modifierFlags.contains(.shift))
        } else if let gutter = gutterAddress(at: point) {
            beginPick(at: gutter, extending: event.modifierFlags.contains(.shift))
        } else if let destination = moveLabels.first(where: { $0.frame.contains(point) })?.destination {
            onClickMoveLabel?(destination)
        } else if let source = sourceLabels.first(where: { $0.frame.contains(point) })?.source {
            onClickSourceFile?(source)
        } else if let hit = contextHits.first(where: { $0.frame.contains(point) }) {
            onClickContext?(hit)
        } else if let toggle = contextToggleHits.first(where: { $0.frame.contains(point) }) {
            onToggleContext?(toggle.file)
        } else if layoutModel?.headerFile(atOffset: point.y) != nil {
            click(at: point)
        } else {
            pressAnnotation(at: point, event: event)
            beginSelection(at: point, clickCount: event.clickCount,
                           extending: event.modifierFlags.contains(.shift), event: event)
        }
    }

    package override func updateTrackingAreas() {
        super.updateTrackingAreas()
        for area in trackingAreas where area.owner === self && area !== annotationTracking { removeTrackingArea(area) }
        guard layoutModel?.picksLines == true else { return }
        addTrackingArea(NSTrackingArea(
            rect: bounds,
            options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
            owner: self, userInfo: nil))
    }

    package override func mouseMoved(with event: NSEvent) {
        updateHover(at: convert(event.locationInWindow, from: nil))
        moveAnnotationPointer(with: event)
    }

    package override func mouseExited(with event: NSEvent) {
        hover = nil
        exitAnnotationPointer()
    }

    package func showAddButton(at address: DiffLineAddress) {
        guard let layoutModel, let row = layoutModel.position(of: address) else { return }
        hover = (row, layoutModel.mode == .sideBySide ? address.side : nil)
        needsDisplay = true
    }

    private func updateHover(at point: CGPoint) {
        guard let layoutModel, layoutModel.picksLines,
              let row = layoutModel.position(atOffset: point.y),
              layoutModel.isCodeRow(row) else { return clearHover() }
        let visible = visibleArea
        let columns = layoutModel.columns(inWidth: visible.width, file: row.file)
        let x = point.x - visible.minX
        guard let column = columns.last(where: { x >= $0.minX }),
              layoutModel.line(at: row, side: column.side) != nil else { return clearHover() }
        let next = (row, column.side)
        if hover?.row != next.0 || hover?.side != next.1 { hover = next }
    }

    private func clearHover() {
        if hover != nil { hover = nil }
    }

    private func gutterAddress(at point: CGPoint) -> DiffLineAddress? {
        guard let layoutModel, layoutModel.picksLines,
              let row = layoutModel.position(atOffset: point.y),
              layoutModel.isCodeRow(row) else { return nil }
        let visible = visibleArea
        let x = point.x - visible.minX
        let columns = layoutModel.columns(inWidth: visible.width, file: row.file)
        guard let column = columns.last(where: { x >= $0.minX && x < $0.minX + $0.gutterWidth }),
              let line = layoutModel.line(at: row, side: column.side) else { return nil }
        let side = column.side ?? (line.kind == .deletion ? .old : .new)
        return line.address(in: layoutModel.diffFile(at: row.file).id, side: side)
    }

    private func address(at point: CGPoint, side: DiffSide) -> DiffLineAddress? {
        guard let layoutModel, let row = layoutModel.position(atOffset: point.y),
              let line = layoutModel.line(at: row, side: layoutModel.mode == .sideBySide ? side : nil)
        else { return nil }
        let fileID = layoutModel.diffFile(at: row.file).id
        return line.address(in: fileID, side: side)
    }

    package func pick(_ address: DiffLineAddress, extending: Bool) {
        var anchor = address
        var target = address
        if extending, let current = pickedRange, current.file == address.file {
            let stored = pickAnchor.flatMap { $0.file == current.file && $0.side == current.side ? $0 : nil }
            anchor = stored ?? current.first
            if current.side != address.side,
               let row = layoutModel?.position(of: address),
               let line = layoutModel?.line(at: row, side: current.side),
               let sameSide = line.address(in: current.file, side: current.side) {
                target = sameSide
            }
            if target.side != current.side { target = address }
        }
        guard let range = DiffLineRange(first: anchor, last: target) else { return }
        pickAnchor = anchor
        onLineCursorChange?(target)
        setPickedRange(range)
    }

    private func beginPick(at address: DiffLineAddress, extending: Bool) {
        pick(address, extending: extending)
        if let range = pickedRange {
            let anchor = pickAnchor.flatMap { $0.file == range.file && $0.side == range.side ? $0 : nil } ?? range.first
            pickDrag = (anchor, range.side, nil, nil)
        }
    }

    private func setPickedRange(_ range: DiffLineRange?) {
        pickedRange = range
        onPickRange?(range)
    }

    func continuePick(at point: CGPoint) {
        guard let pickDrag, let target = address(at: point, side: pickDrag.side),
              target.file == pickDrag.anchor.file,
              let range = DiffLineRange(first: pickDrag.anchor, last: target) else { return }
        onLineCursorChange?(target)
        if range != pickedRange { setPickedRange(range) }
    }

    func endPickDrag() {
        pickDrag?.timer?.invalidate()
        pickDrag = nil
    }
}

/// The current file's header, held at the top while its rows scroll beneath.
@MainActor
package final class StickyHeaderView: NSView {
    var theme = DiffTheme.system
    var layoutModel: DiffLayout?
    package var file: Int?
    var onClick: ((Int) -> Void)?
    var onClickSourceFile: ((DiffFileID) -> Void)?
    var onToggleContext: ((Int) -> Void)?
    weak var scrollView: NSScrollView?
    private var sourceHit: (source: DiffFileID, frame: CGRect)?
    private var contextToggleHit: CGRect?

    package override var isFlipped: Bool { true }

    package override func draw(_ dirtyRect: NSRect) {
        guard let layoutModel, let file, file < layoutModel.fileCount,
              let context = NSGraphicsContext.current?.cgContext else { return }
        let hits = RowPainter(layout: layoutModel, theme: theme, context: context, visible: bounds)
            .drawFileHeader(file: file, in: bounds)
        sourceHit = hits.source
        contextToggleHit = hits.contextToggle
    }

    package override func mouseDown(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        if let sourceHit, sourceHit.frame.contains(point) {
            onClickSourceFile?(sourceHit.source)
            return
        }
        if let contextToggleHit, contextToggleHit.contains(point), let file {
            onToggleContext?(file)
            return
        }
        if let file { onClick?(file) }
    }

    /// The overlay sits outside the scroll view, which must still get the wheel.
    package override func scrollWheel(with event: NSEvent) {
        scrollView?.scrollWheel(with: event)
    }
}
