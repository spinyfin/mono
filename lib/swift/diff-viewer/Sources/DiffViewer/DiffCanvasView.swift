import AppKit
import DiffModel

/// The document view: as tall as the whole diff, drawing only the rows that
/// meet the rectangle it is asked for.
@MainActor
package final class DiffCanvasView: NSView {
    var theme = DiffTheme.system
    var layoutModel: DiffLayout?
    var words: ChangedWordStore?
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
    var onMouseDown: (() -> Void)?
    var onClickHeader: ((Int) -> Void)?
    /// Reports a drawn line that reaches further right than the view does.
    var onWiderContent: ((CGFloat) -> Void)?

    /// Rows painted by the last draw, so tests can bound the work.
    package private(set) var paintedRows = 0
    package var cachedLines: Int { cache.count }

    package override var isFlipped: Bool { true }
    package override var isOpaque: Bool { true }

    package override func draw(_ dirtyRect: NSRect) {
        paintedRows = 0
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
            widest = max(widest, paint(position, row: row, with: painter, in: layoutModel))
            paintedRows += 1
            next = layoutModel.position(after: position)
        }
        // One viewport of overscan above and below.
        cache.prune(keeping: (visible.minY - visible.height)...(visible.maxY + visible.height))
        if widest > bounds.width { onWiderContent?(widest) }
    }

    /// Returns how far right the row's content reaches.
    private func paint(_ position: DiffRowPosition, row: CGRect, with painter: RowPainter,
                       in layout: DiffLayout) -> CGFloat {
        let document = layout.document
        switch layout[position] {
        case .fileHeader:
            painter.drawFileHeader(file: position.file, in: row)
        case .notice:
            painter.drawNotice(DiffLayout.notice(for: document.files[position.file]), in: row)
        case let .hunkHeader(hunk):
            painter.drawHunkHeader(layout.hunkTitle(file: position.file, hunk: hunk), in: row)
        case let .lines(hunk, old, new):
            guard let index = new ?? old else { break }
            let line = document.files[position.file].hunks[hunk].lines[index]
            let laidOut = cache.line(at: position, top: row.minY, metrics: layout.metrics) {
                document.bytes[line.byteRange]
            }
            let ranges = line.kind == .context ? [] : words?.ranges(file: position.file, hunk: hunk)[index] ?? []
            var selected: (range: Range<Int>, continues: Bool)?
            if let selection, selection.start.row <= position, position <= selection.end.row {
                // A cut line runs on past what is shown, so whatever is selected
                // to its end reaches past it too. Not worth decoding to measure.
                let length = laidOut.text.isTruncated ? Int.max : laidOut.text.string.utf16.count
                selected = selection.span(at: position, length: length)
            }
            painter.drawCode(line, laidOut, words: ranges, selected: selected, in: row)
            // Room for the trailing badges of a truncated or unterminated line.
            let badges = laidOut.text.isTruncated || line.hasNoFinalNewline ? 48 * layout.metrics.advance : 0
            return layout.gutterWidth + 2 * layout.metrics.codePadding + laidOut.width + badges
        }
        return 0
    }

    /// Toggles the file whose header is at `point`.
    package func click(at point: CGPoint) {
        if let file = layoutModel?.headerFile(atOffset: point.y) { onClickHeader?(file) }
    }

    package override func mouseDown(with event: NSEvent) {
        onMouseDown?()
        endDrag()
        let point = convert(event.locationInWindow, from: nil)
        if layoutModel?.headerFile(atOffset: point.y) != nil {
            click(at: point)
        } else {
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
    weak var scrollView: NSScrollView?

    package override var isFlipped: Bool { true }

    package override func draw(_ dirtyRect: NSRect) {
        guard let layoutModel, let file, file < layoutModel.fileCount,
              let context = NSGraphicsContext.current?.cgContext else { return }
        RowPainter(layout: layoutModel, theme: theme, context: context, visible: bounds)
            .drawFileHeader(file: file, in: bounds)
    }

    package override func mouseDown(with event: NSEvent) {
        if let file { onClick?(file) }
    }

    /// The overlay sits outside the scroll view, which must still get the wheel.
    package override func scrollWheel(with event: NSEvent) {
        scrollView?.scrollWheel(with: event)
    }
}
