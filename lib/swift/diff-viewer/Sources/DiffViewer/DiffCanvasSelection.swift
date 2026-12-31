import AppKit
import DiffModel

/// What one step of a selection covers.
enum DiffGranularity {
    case character, word, line
}

/// How a key moves the head of the selection.
enum DiffMovement {
    case character(forward: Bool)
    case word(forward: Bool)
    case lineBoundary(forward: Bool)
    case lines(Int)
    case document(forward: Bool)
}

/// A mouse selection in progress.
struct DiffDrag {
    let granularity: DiffGranularity
    /// The unit first pressed, which stays selected whichever way the drag goes.
    var origin: DiffSelection
    var event: NSEvent
    /// Keeps scrolling while the pointer rests outside the view.
    var timer: Timer?
}

extension DiffCanvasView {
    // MARK: Geometry

    var visibleArea: CGRect { enclosingScrollView?.documentVisibleRect ?? bounds }

    private func codeX(side: DiffSide?, file: Int, in layout: DiffLayout) -> CGFloat {
        layout.codeX(layout.column(side, inWidth: visibleArea.width, file: file))
    }

    /// The column under `point`; nil when there is only one.
    func side(at point: CGPoint) -> DiffSide? {
        let visible = visibleArea
        guard let layoutModel, let file = layoutModel.file(atOffset: point.y) else { return nil }
        return layoutModel.columns(inWidth: visible.width, file: file).last { point.x - visible.minX >= $0.minX }?.side
    }

    /// The caret position in a column nearest to `point`, which may be outside it.
    private func position(at point: CGPoint, side: DiffSide?) -> DiffTextPosition? {
        guard let layoutModel, layoutModel.fileCount > 0 else { return nil }
        guard let row = layoutModel.position(atOffset: point.y) else {
            return point.y < 0 ? layoutModel.documentStart : layoutModel.documentEnd(side: side)
        }
        let visible = visibleArea
        let column = layoutModel.column(side, inWidth: visible.width, file: row.file)
        // The gutter is pinned over the code that has scrolled beneath it.
        let gutterEdge = visible.minX + column.minX + column.gutterWidth
        guard let line = layoutModel.line(at: row, side: side), point.x >= gutterEdge else {
            return DiffTextPosition(row: row, offset: 0)
        }
        // With another column to the right, a pointer over that one reaches only
        // as far as this one shows.
        let x = column.maxX < visible.width ? min(point.x, visible.minX + column.maxX) : point.x
        let laidOut = laidOutLine(line, at: row, side: side, in: layoutModel)
        let origin = laidOut.wraps ? layoutModel.wrappedCodeX(column, visibleMinX: visible.minX) : layoutModel.codeX(column)
        return offset(atX: x - origin, atY: point.y, of: line, at: row, laidOut: laidOut, in: layoutModel)
    }

    /// The selection a drag between two points makes.
    package func selection(from: CGPoint, to: CGPoint) -> DiffSelection? {
        let side = side(at: from)
        guard let anchor = position(at: from, side: side), let head = position(at: to, side: side) else { return nil }
        return DiffSelection(anchor: anchor, head: head, side: side)
    }

    /// Past the drawn part of a cut line counts as the end of the whole line.
    private func offset(atX x: CGFloat, atY y: CGFloat? = nil, of line: DiffLine, at row: DiffRowPosition,
                        laidOut: LaidOutLine, in layout: DiffLayout) -> DiffTextPosition {
        let fragIndex = fragmentIndex(atY: y, of: laidOut, row: row, in: layout)
        let fragment = laidOut.fragments[fragIndex]
        let isLast = fragIndex == laidOut.fragments.count - 1
        let localX = x - (fragIndex > 0 ? laidOut.continuationIndent : 0)
        if laidOut.text.isTruncated, isLast, localX >= fragment.width {
            return DiffTextPosition(row: row, offset: layout.string(of: line, inFile: row.file, at: row).utf16.count)
        }
        let raw: Int
        if laidOut.wraps, localX >= fragment.width {
            raw = fragmentEnd(fragment, isLast: isLast, in: laidOut.text.string)
        } else {
            let index = CTLineGetStringIndexForPosition(fragment.line, CGPoint(x: localX, y: 0))
            let upper = fragmentEnd(fragment, isLast: isLast, in: laidOut.text.string)
            raw = min(max(fragment.range.lowerBound, index), upper)
        }
        return DiffTextPosition(row: row, offset: raw,
                                affinity: caretAffinity(offset: raw, fragment: fragment, isLast: isLast))
    }

    private func fragmentIndex(atY y: CGFloat?, of laidOut: LaidOutLine, row: DiffRowPosition,
                               in layout: DiffLayout) -> Int {
        guard laidOut.fragments.count > 1, let y else { return 0 }
        let index = Int(((y - layout.offset(of: row)) / layout.metrics.lineHeight).rounded(.down))
        return min(max(0, index), laidOut.fragments.count - 1)
    }

    /// The highest offset that still resolves to `fragment`. Non-final fragments
    /// share `range.upperBound` with the next fragment's `lowerBound`. Step back
    /// over a trailing whitespace break so the caret stays on this visual line;
    /// keep `upperBound` when the last grapheme is visible text (CJK, a hyphen,
    /// or a broken identifier). `caretAffinity` then pins that shared offset to
    /// this fragment.
    private func fragmentEnd(_ fragment: LineText.Fragment, isLast: Bool, in string: String) -> Int {
        guard !isLast, fragment.range.upperBound > fragment.range.lowerBound else {
            return fragment.range.upperBound
        }
        let text = string as NSString
        guard fragment.range.upperBound <= text.length else { return fragment.range.lowerBound }
        let last = text.rangeOfComposedCharacterSequence(at: fragment.range.upperBound - 1)
        let grapheme = text.substring(with: last)
        if grapheme.unicodeScalars.contains(where: { !CharacterSet.whitespacesAndNewlines.contains($0) }) {
            return fragment.range.upperBound
        }
        return max(fragment.range.lowerBound, last.location)
    }

    /// Upstream when `offset` sits on a wrap boundary at the end of `fragment`.
    private func caretAffinity(offset: Int, fragment: LineText.Fragment, isLast: Bool) -> DiffCaretAffinity {
        !isLast && offset == fragment.range.upperBound ? .upstream : .downstream
    }

    /// The visual line `offset` belongs to. At a wrap boundary, upstream affinity
    /// stays on the fragment that ends there.
    private func fragmentIndex(for offset: Int, affinity: DiffCaretAffinity, of laidOut: LaidOutLine) -> Int {
        let fragments = laidOut.fragments
        guard fragments.count > 1 else { return 0 }
        if affinity == .upstream,
           let index = fragments.lastIndex(where: { $0.range.upperBound == offset && $0.range.lowerBound < offset }) {
            return index
        }
        return fragments.lastIndex(where: { $0.range.lowerBound <= offset }) ?? 0
    }

    /// Where the caret for `position` is drawn, in the canvas.
    func caretRect(for position: DiffTextPosition, side: DiffSide?) -> CGRect? {
        guard let layoutModel, position.row.file < layoutModel.fileCount,
              position.row.row < layoutModel.rowCount(inFile: position.row.file) else { return nil }
        var x: CGFloat = 0
        var y = layoutModel.offset(of: position.row)
        var height = layoutModel.height(of: position.row)
        if let line = layoutModel.line(at: position.row, side: side) {
            let laidOut = laidOutLine(line, at: position.row, side: side, in: layoutModel)
            let shown = min(position.offset, laidOut.text.string.utf16.count)
            let index = fragmentIndex(for: shown, affinity: position.affinity, of: laidOut)
            let fragment = laidOut.fragments[index]
            let origin = laidOut.wraps
                ? layoutModel.wrappedCodeX(layoutModel.column(side, inWidth: visibleArea.width, file: position.row.file),
                                           visibleMinX: visibleArea.minX)
                : codeX(side: side, file: position.row.file, in: layoutModel)
            x = laidOut.fragmentX(index, codeX: origin) + CTLineGetOffsetForStringIndex(fragment.line, shown, nil)
            y += CGFloat(index) * layoutModel.metrics.lineHeight
            height = layoutModel.metrics.lineHeight
        }
        return CGRect(x: x, y: y, width: 1, height: height)
    }

    // MARK: Mouse

    /// The word, line or caret at `position`.
    private func unit(_ granularity: DiffGranularity, at position: DiffTextPosition,
                      side: DiffSide?) -> DiffSelection {
        let caret = DiffSelection(caret: position, side: side)
        guard let layoutModel, let line = layoutModel.line(at: position.row, side: side) else { return caret }
        switch granularity {
        case .character:
            return caret
        case .word:
            let string = layoutModel.string(of: line, inFile: position.row.file, at: position.row)
            let length = string.utf16.count
            guard length > 0 else { return caret }
            let word = NSAttributedString(string: string).doubleClick(at: min(position.offset, length - 1))
            return DiffSelection(anchor: DiffTextPosition(row: position.row, offset: word.lowerBound),
                                 head: DiffTextPosition(row: position.row, offset: word.upperBound), side: side)
        case .line:
            // Takes the line break too, as a text view does.
            let next = DiffTextPosition(file: position.row.file, row: position.row.row + 1)
            return DiffSelection(anchor: DiffTextPosition(row: position.row, offset: 0), head: next, side: side)
        }
    }

    /// Starts a selection, or with `extending` moves the head of the current one.
    package func beginSelection(at point: CGPoint, clickCount: Int, extending: Bool, event: NSEvent) {
        let extended = extending ? selection : nil
        // Extending stays in the selection's column, wherever the click lands.
        let side = if let extended { extended.side } else { side(at: point) }
        guard let position = position(at: point, side: side) else { return }
        let granularity: DiffGranularity = clickCount >= 3 ? .line : clickCount == 2 ? .word : .character
        let origin = if let extended {
            DiffSelection(caret: extended.anchor, side: side)
        } else {
            unit(granularity, at: position, side: side)
        }
        drag = DiffDrag(granularity: granularity, origin: origin, event: event)
        selection = origin
        if extending { extendSelection(to: position) }
    }

    private func extendSelection(to position: DiffTextPosition) {
        guard let drag else { return }
        let side = drag.origin.side
        let reached = unit(drag.granularity, at: position, side: side)
        selection = reached.start < drag.origin.start
            ? DiffSelection(anchor: drag.origin.end, head: reached.start, side: side)
            : DiffSelection(anchor: drag.origin.start, head: max(reached.end, drag.origin.end), side: side)
    }

    package override func mouseDragged(with event: NSEvent) {
        if pickDrag != nil {
            pickDrag?.event = event
            if pickDrag?.timer == nil {
                let timer = Timer(timeInterval: 0.05, repeats: true) { [weak self] timer in
                    guard let self else { return timer.invalidate() }
                    MainActor.assumeIsolated { self.continuePickDrag() }
                }
                RunLoop.main.add(timer, forMode: .common)
                pickDrag?.timer = timer
            }
            continuePickDrag()
            return
        }
        guard drag != nil else { return }
        dragAnnotation(to: convert(event.locationInWindow, from: nil))
        drag?.event = event
        if drag?.timer == nil {
            let timer = Timer(timeInterval: 0.05, repeats: true) { [weak self] timer in
                guard let self else { return timer.invalidate() }
                MainActor.assumeIsolated { self.continueDrag() }
            }
            RunLoop.main.add(timer, forMode: .common)
            drag?.timer = timer
        }
        continueDrag()
    }

    private func continuePickDrag() {
        guard let event = pickDrag?.event else { return }
        autoscroll(with: event)
        continuePick(at: convert(event.locationInWindow, from: nil))
    }

    private func continueDrag() {
        guard let event = drag?.event else { return }
        autoscroll(with: event)
        let point = convert(event.locationInWindow, from: nil)
        if let position = position(at: point, side: drag?.origin.side) { extendSelection(to: position) }
    }

    package override func mouseUp(with event: NSEvent) {
        endDrag()
        releaseAnnotation(at: convert(event.locationInWindow, from: nil))
        endPickDrag()
    }

    func endDrag() {
        drag?.timer?.invalidate()
        drag = nil
    }

    // MARK: Keyboard

    /// Moves the head of the selection. Without one, it starts at `fallback`.
    func moveSelectionHead(_ movement: DiffMovement, from fallback: DiffSelection) {
        guard let layoutModel else { return }
        var selection = selection ?? fallback
        var goal: CGFloat?
        let head = selection.head
        let side = selection.side
        switch movement {
        case let .character(forward):
            selection.head = step(from: head, forward: forward, side: side, in: layoutModel) { string, offset in
                let text = string as NSString
                let range = text.rangeOfComposedCharacterSequence(at: forward ? offset : offset - 1)
                return forward ? range.upperBound : range.location
            }
        case let .word(forward):
            selection.head = step(from: head, forward: forward, side: side, in: layoutModel) { string, offset in
                NSAttributedString(string: string).nextWord(from: offset, forward: forward)
            }
        case let .lineBoundary(forward):
            if let line = layoutModel.line(at: head.row, side: side) {
                let laidOut = laidOutLine(line, at: head.row, side: side, in: layoutModel)
                if laidOut.wraps, laidOut.fragments.count > 1 {
                    let fragIndex = fragmentIndex(for: head.offset, affinity: head.affinity, of: laidOut)
                    let fragment = laidOut.fragments[fragIndex]
                    let isLast = fragIndex == laidOut.fragments.count - 1
                    if forward {
                        let offset = isLast && laidOut.text.isTruncated
                            ? layoutModel.string(of: line, inFile: head.row.file, at: head.row).utf16.count
                            : fragmentEnd(fragment, isLast: isLast, in: laidOut.text.string)
                        selection.head.offset = offset
                        selection.head.affinity = caretAffinity(offset: offset, fragment: fragment, isLast: isLast)
                    } else {
                        selection.head.offset = fragment.range.lowerBound
                        selection.head.affinity = .downstream
                    }
                } else {
                    selection.head.offset = forward
                        ? layoutModel.string(of: line, inFile: head.row.file, at: head.row).utf16.count : 0
                    selection.head.affinity = .downstream
                }
            }
        case let .lines(count):
            let column = layoutModel.column(side, inWidth: visibleArea.width, file: head.row.file)
            let headWraps = layoutModel.line(at: head.row, side: side)
                .map { laidOutLine($0, at: head.row, side: side, in: layoutModel).wraps } ?? false
            let start = headWraps
                ? layoutModel.wrappedCodeX(column, visibleMinX: visibleArea.minX)
                : layoutModel.codeX(column)
            let x = goalX ?? caretRect(for: head, side: side).map { max(0, $0.minX - start) } ?? 0
            goal = x
            selection.head = vertical(from: head, count: count, x: x, side: side, in: layoutModel)
        case let .document(forward):
            selection.head = forward ? layoutModel.documentEnd(side: side) : layoutModel.documentStart
        }
        self.selection = selection
        // Kept so that passing a short line does not lose the column.
        goalX = goal
    }

    /// One character or word along the line, or on to the neighbouring line.
    private func step(from head: DiffTextPosition, forward: Bool, side: DiffSide?, in layout: DiffLayout,
                      within: (String, Int) -> Int) -> DiffTextPosition {
        if let line = layout.line(at: head.row, side: side) {
            let string = layout.string(of: line, inFile: head.row.file, at: head.row)
            let length = string.utf16.count
            let offset = min(head.offset, length)
            if forward ? offset < length : offset > 0 {
                return DiffTextPosition(row: head.row, offset: within(string, offset))
            }
        }
        guard let row = layout.lineRow(from: head.row, forward: forward, side: side),
              let line = layout.line(at: row, side: side) else { return head }
        return DiffTextPosition(row: row, offset: forward ? 0 : layout.string(of: line, inFile: row.file, at: row).utf16.count)
    }

    private func vertical(from head: DiffTextPosition, count: Int, x: CGFloat, side: DiffSide?,
                          in layout: DiffLayout) -> DiffTextPosition {
        let forward = count > 0
        var remaining = abs(count)
        var row = head.row
        var columnOffset = head.offset
        var affinity = head.affinity
        while remaining > 0 {
            let current = layout.line(at: row, side: side)
            if let line = current {
                let laidOut = laidOutLine(line, at: row, side: side, in: layout)
                if laidOut.wraps, laidOut.fragments.count > 1 {
                    let currentIndex = fragmentIndex(for: columnOffset, affinity: affinity, of: laidOut)
                    let nextIndex = currentIndex + (forward ? 1 : -1)
                    if laidOut.fragments.indices.contains(nextIndex) {
                        remaining -= 1
                        let landed = index(atX: x, of: laidOut, fragment: nextIndex, row: row, line: line, in: layout)
                        columnOffset = landed.offset
                        affinity = landed.affinity
                        continue
                    }
                }
            }
            guard let next = layout.lineRow(from: row, forward: forward, side: side) else {
                guard let line = current else { return head }
                let end = forward ? layout.string(of: line, inFile: row.file, at: row).utf16.count : 0
                return DiffTextPosition(row: row, offset: end)
            }
            remaining -= 1
            row = next
            guard let nextLine = layout.line(at: row, side: side) else { return head }
            let nextLaidOut = laidOutLine(nextLine, at: row, side: side, in: layout)
            let fragIndex = forward ? 0 : nextLaidOut.fragments.count - 1
            let landed = index(atX: x, of: nextLaidOut, fragment: fragIndex, row: row, line: nextLine, in: layout)
            columnOffset = landed.offset
            affinity = landed.affinity
        }
        return DiffTextPosition(row: row, offset: columnOffset, affinity: affinity)
    }

    /// Like a click: past the drawn part of a cut line is the end of the whole line.
    private func index(atX x: CGFloat, of laidOut: LaidOutLine, fragment fragIndex: Int, row: DiffRowPosition,
                       line: DiffLine, in layout: DiffLayout) -> (offset: Int, affinity: DiffCaretAffinity) {
        let fragment = laidOut.fragments[fragIndex]
        let isLast = fragIndex == laidOut.fragments.count - 1
        let localX = x - (fragIndex > 0 ? laidOut.continuationIndent : 0)
        if laidOut.text.isTruncated, isLast, localX >= fragment.width {
            return (layout.string(of: line, inFile: row.file, at: row).utf16.count, .downstream)
        }
        let upper = fragmentEnd(fragment, isLast: isLast, in: laidOut.text.string)
        let raw = localX >= fragment.width
            ? upper
            : min(max(fragment.range.lowerBound, CTLineGetStringIndexForPosition(fragment.line, CGPoint(x: localX, y: 0))),
                  upper)
        return (raw, caretAffinity(offset: raw, fragment: fragment, isLast: isLast))
    }
}
