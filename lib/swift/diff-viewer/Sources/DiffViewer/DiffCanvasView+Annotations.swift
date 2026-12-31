import AppKit
import DiffModel

/// Where marks are, and what the pointer and VoiceOver do with them. Rectangles
/// are computed from the current layout when asked, never kept from a draw.
extension DiffCanvasView {
    func setAnnotations(_ items: [DiffAnnotation]) {
        dismissAnnotations(.annotationsChanged)
        annotations.replace(with: items)
        // Without annotations the view tracks nothing.
        if items.isEmpty {
            if let annotationTracking { removeTrackingArea(annotationTracking) }
            annotationTracking = nil
        } else if annotationTracking == nil {
            let area = NSTrackingArea(rect: .zero,
                                      options: [.mouseMoved, .mouseEnteredAndExited, .activeInActiveApp,
                                                .inVisibleRect],
                                      owner: self)
            addTrackingArea(area)
            annotationTracking = area
        }
        resetAccessibility()
        needsDisplay = true
    }

    /// Ends whatever was reported, because it may no longer be where it was.
    func dismissAnnotations(_ reason: DiffAnnotationDismissal) {
        annotations.pressed = nil
        guard annotations.reported else { return }
        annotations.reported = false
        annotations.hovered = nil
        onAnnotationEvent?(.dismissed(reason))
    }

    // MARK: Geometry

    /// What the sticky header leaves in sight.
    private var uncoveredArea: CGRect {
        var area = visibleArea
        area.origin.y += coveredHeight
        area.size.height = max(0, area.height - coveredHeight)
        return area
    }

    private func markedLine(_ mark: DiffMark) -> (line: DiffLine, laidOut: LaidOutLine)? {
        guard let layoutModel, mark.index < annotations.items.count,
              let line = layoutModel.line(at: mark.row, side: mark.side) else { return nil }
        let file = layoutModel.diffFile(at: mark.row.file).id
        guard annotations.indices(of: line, in: file, column: mark.side).contains(mark.index) else { return nil }
        return (line, laidOutLine(line, at: mark.row, side: mark.side, in: layoutModel))
    }

    /// The mark's fragments where they are drawn, however much of them is in view.
    func annotationRects(of mark: DiffMark) -> [CGRect] {
        guard let layoutModel, let marked = markedLine(mark) else { return [] }
        let column = layoutModel.column(mark.side, inWidth: visibleArea.width, file: mark.row.file)
        let x = marked.laidOut.wraps
            ? layoutModel.wrappedCodeX(column, visibleMinX: visibleArea.minX)
            : layoutModel.codeX(column)
        return marked.laidOut.rects(of: annotations.items[mark.index].range, x: x,
                                    top: layoutModel.offset(of: mark.row),
                                    lineHeight: layoutModel.metrics.lineHeight)
    }

    /// The parts of those fragments the user can see: not under a gutter, the
    /// other column or the sticky header.
    func visibleAnnotationRects(of mark: DiffMark) -> [CGRect] {
        guard let layoutModel, mark.row.file < layoutModel.fileCount else { return [] }
        let visible = visibleArea
        let column = layoutModel.column(mark.side, inWidth: visible.width, file: mark.row.file)
        let left = visible.minX + column.minX + column.gutterWidth
        let right = column.maxX >= visible.width ? visible.maxX : visible.minX + column.maxX
        let code = CGRect(x: left, y: uncoveredArea.minY, width: max(0, right - left), height: uncoveredArea.height)
        return annotationRects(of: mark).map { $0.intersection(code) }
            .filter { !$0.isNull && $0.width > 0.5 && $0.height > 0.5 }
    }

    /// The marks of one row, column by column.
    func annotationMarks(in row: DiffRowPosition) -> [DiffMark] {
        guard !annotations.isEmpty, let layoutModel else { return [] }
        let file = layoutModel.diffFile(at: row.file).id
        return layoutModel.columns(inWidth: visibleArea.width, file: row.file).flatMap { column -> [DiffMark] in
            guard let line = layoutModel.line(at: row, side: column.side) else { return [] }
            return annotations.indices(of: line, in: file, column: column.side)
                .map { DiffMark(index: $0, row: row, side: column.side) }
        }
    }

    /// The mark under `point`, with the visible fragment holding it. Where
    /// marks overlap, the first in the host's order wins.
    func annotationMark(at point: CGPoint) -> (mark: DiffMark, rect: CGRect)? {
        guard !annotations.isEmpty, let layoutModel, uncoveredArea.contains(point),
              let row = layoutModel.position(atOffset: point.y) else { return nil }
        let side = side(at: point)
        for mark in annotationMarks(in: row) where mark.side == side {
            if let rect = visibleAnnotationRects(of: mark).first(where: { $0.contains(point) }) {
                return (mark, rect)
            }
        }
        return nil
    }

    // MARK: Events

    /// `rect` is in the canvas; the host is told in the diff view's coordinates.
    private func target(_ mark: DiffMark, rect: CGRect) -> DiffAnnotationTarget {
        let item = annotations.items[mark.index]
        let space = enclosingScrollView?.superview ?? self
        return DiffAnnotationTarget(id: item.id, address: item.address, rect: space.convert(rect, from: self))
    }

    func activateAnnotation(_ mark: DiffMark, rect: CGRect, by trigger: DiffAnnotationTrigger) {
        annotations.reported = true
        onAnnotationEvent?(.activated(target(mark, rect: rect), trigger))
    }

    private func hover(_ hit: (mark: DiffMark, rect: CGRect)?) {
        if let hovered = annotations.hovered {
            if hovered.mark == hit?.mark { return }
            annotations.hovered = nil
            onAnnotationEvent?(.hoverExited(hovered.target))
        }
        // The host may have changed the annotations or scrolled in answer.
        guard let hit, hit.mark.index < annotations.items.count else { return }
        let target = target(hit.mark, rect: hit.rect)
        annotations.hovered = (hit.mark, target)
        annotations.reported = true
        onAnnotationEvent?(.hoverEntered(target))
    }

    /// Whether another view, such as a host's card, is over that point.
    private func isObscured(_ locationInWindow: CGPoint) -> Bool {
        guard let content = window?.contentView else { return false }
        let point = content.superview?.convert(locationInWindow, from: nil) ?? locationInWindow
        guard let hit = content.hitTest(point) else { return false }
        return !hit.isDescendant(of: self)
    }

    package override func mouseMoved(with event: NSEvent) {
        guard !annotations.isEmpty else { return super.mouseMoved(with: event) }
        let point = convert(event.locationInWindow, from: nil)
        hover(isObscured(event.locationInWindow) ? nil : annotationMark(at: point))
    }

    package override func mouseExited(with event: NSEvent) {
        hover(nil)
    }

    /// Remembers a plain single click on a mark. Selection starts as usual.
    func pressAnnotation(at point: CGPoint, event: NSEvent) {
        annotations.pressed = nil
        guard event.clickCount == 1, event.modifierFlags.isDisjoint(with: [.shift, .control, .option, .command]),
              let hit = annotationMark(at: point) else { return }
        annotations.pressed = (hit.mark, point)
    }

    /// A press that travels is a drag, which selects instead.
    func dragAnnotation(to point: CGPoint) {
        guard let pressed = annotations.pressed else { return }
        if hypot(point.x - pressed.point.x, point.y - pressed.point.y) > 3 { annotations.pressed = nil }
    }

    func releaseAnnotation(at point: CGPoint) {
        guard let pressed = annotations.pressed else { return }
        annotations.pressed = nil
        guard selection?.isEmpty != false, let hit = annotationMark(at: point), hit.mark == pressed.mark else { return }
        activateAnnotation(hit.mark, rect: hit.rect, by: .pointer)
    }

    // MARK: Accessibility

    /// One action for each marked name on the row, named by its text.
    func annotationActions(for row: DiffRowPosition) -> [NSAccessibilityCustomAction] {
        annotationMarks(in: row).compactMap { mark in
            guard let laidOut = markedLine(mark)?.laidOut,
                  let range = laidOut.characters(in: annotations.items[mark.index].range) else { return nil }
            let name = (laidOut.text.string as NSString).substring(with: NSRange(range))
            return NSAccessibilityCustomAction(name: "Open \(name)") { [weak self] in
                MainActor.assumeIsolated { self?.onPerformAnnotation?(mark) ?? false }
            }
        }
    }

    package override func accessibilityHelp() -> String? {
        annotations.isEmpty ? nil : "Press A or Shift-A to move between marked names, and Return to open one."
    }
}
