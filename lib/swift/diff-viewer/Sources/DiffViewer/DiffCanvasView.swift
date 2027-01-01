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
    var layoutModel: DiffLayout?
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
    var coveredHeight: CGFloat = 0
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

    package override func draw(_ dirtyRect: NSRect) {
        paintedRows = 0
        // A partial redraw would otherwise drop labels that are still on screen.
        moveLabels.removeAll { $0.frame.intersects(dirtyRect) }
        sourceLabels.removeAll { $0.frame.intersects(dirtyRect) }
        contextHits.removeAll { $0.frame.intersects(dirtyRect) }
        contextToggleHits.removeAll { $0.frame.intersects(dirtyRect) }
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
                let painted = paint(line, at: position, in: column, words: words, moved: moved,
                                    moveLabel: moveLabel, row: row, with: painter, in: layout)
                if let frame = painted.label, let destination = address.flatMap({ layout.moves.partner(of: $0) }) {
                    moveLabels.append((frame, destination))
                }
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
        let columns = layout.columns(inWidth: painter.visible.width, file: position.file)
        var widest: CGFloat = 0
        for column in columns {
            let painted = paint(line, at: position, in: column, words: [], moved: false, moveLabel: nil,
                                row: row, with: painter, in: layout)
            widest = max(widest, painted.width)
        }
        if columns.count > 1 { painter.drawDivider(before: columns[1], in: row) }
        return widest
    }

    private func paint(_ line: DiffLine, at position: DiffRowPosition, in column: DiffColumn, words: [Range<Int>],
                       moved: Bool, moveLabel: String?, row: CGRect, with painter: RowPainter,
                       in layout: DiffLayout) -> (width: CGFloat, label: CGRect?) {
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
        return painter.drawCode(line, laidOut, words: words, selected: selected, moved: moved, moveLabel: moveLabel,
                                marks: marks, in: column, of: row)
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
        let point = convert(event.locationInWindow, from: nil)
        if let destination = moveLabels.first(where: { $0.frame.contains(point) })?.destination {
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
