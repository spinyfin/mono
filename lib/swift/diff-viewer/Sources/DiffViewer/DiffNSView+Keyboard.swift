import AppKit
import DiffModel

/// Keys, the Edit menu's commands, and next and previous file and hunk. The
/// commands are actions, so a host's menu items can send them up the responder
/// chain.
extension DiffNSView: NSUserInterfaceValidations {
    public override var acceptsFirstResponder: Bool { true }

    public override func keyDown(with event: NSEvent) {
        let characters = event.charactersIgnoringModifiers ?? ""
        if event.modifierFlags.isDisjoint(with: [.command, .control, .option]) {
            switch characters {
            case "]": return showNextFile(nil)
            case "[": return showPreviousFile(nil)
            case "n": return showNextHunk(nil)
            case "p": return showPreviousHunk(nil)
            case "=", "+": return expandNearestGap(all: false)
            case "*": return expandNearestGap(all: true)
            case "-": return resetCurrentFileContext()
            case " ": return scrollPage(forward: !event.modifierFlags.contains(.shift))
            case "\u{1b}" where pickedRange != nil: return clearPickedRange()
            case "a" where linePickingEnabled: return pickCurrentLine()
            case "A" where linePickingEnabled: return extendPickedRange()
            case "m" where !marks.isEmpty: return showMark(forward: true)
            case "M" where !marks.isEmpty: return showMark(forward: false)
            default: if handleAnnotationKey(characters) { return }
            }
        }
        // Arrows, paging keys, Home and End are turned into the commands below;
        // other keys are left to the host.
        if let key = characters.unicodeScalars.first, (0xF700...0xF8FF).contains(key.value) {
            interpretKeyEvents([event])
        } else {
            super.keyDown(with: event)
        }
    }

    // MARK: Copy and select

    /// The selected source text, without line numbers or change markers. Nil
    /// when nothing is selected.
    public var selectedText: String? {
        guard let model, let selection = canvas.selection else { return nil }
        let text = model.text(in: selection)
        return text.isEmpty ? nil : text
    }

    @objc public func copy(_ sender: Any?) {
        guard let selectedText else { return }
        pasteboard.clearContents()
        pasteboard.setString(selectedText, forType: .string)
    }

    /// Side by side, takes the column holding the selection, or else the new one.
    public override func selectAll(_ sender: Any?) {
        guard let model, model.fileCount > 0 else { return }
        let side = model.mode == .sideBySide ? canvas.selection?.side ?? .new : nil
        canvas.selection = DiffSelection(anchor: model.documentStart, head: model.documentEnd(side: side), side: side)
    }

    public func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        switch item.action {
        case #selector(copy(_:)): canvas.selection?.isEmpty == false
        case #selector(showNextAnnotation(_:)), #selector(showPreviousAnnotation(_:)): !canvas.annotations.isEmpty
        case #selector(activateAnnotation(_:)): canvas.annotations.focused != nil
        default: model?.fileCount ?? 0 > 0
        }
    }

    // MARK: Hidden context

    private func expandNearestGap(all: Bool) {
        guard let model, let row = keyboardContextRow else { return }
        guard let target = model.nearestContextGap(at: row) else { return }
        let before = model.expansion(ofFile: target.file)?.revealed[target.gap]
        let anchor = model.anchor(of: row)
        let chosen: DiffContextExpand
        if all {
            chosen = .all
        } else {
            let offers = model.expansion(ofFile: target.file)?.offers(gap: target.gap)
            if offers?.fromBelow == true, case let .hunkHeader(hunk) = model[row], model.contextGap(target.gap, inFile: target.file)?.index == hunk {
                chosen = .fromBelow
            } else if offers?.fromBelow == true, case let .lines(hunk, _, _) = model[row], model.contextGap(target.gap, inFile: target.file)?.index == hunk {
                chosen = .fromBelow
            } else if offers?.fromAbove == true {
                chosen = .fromAbove
            } else if offers?.fromBelow == true {
                chosen = .fromBelow
            } else {
                chosen = .all
            }
        }
        expandContext(chosen, file: target.file, gap: target.gap)
        revealExpandedLines(inFile: target.file, gap: target.gap, before: before, anchor: anchor)
    }

    /// Expands a gap from a user-initiated gap control (click or accessibility
    /// action) and scrolls up if all newly revealed lines landed above the
    /// sticky header.
    package func expandContextFromControl(_ amount: DiffContextExpand, file: Int, gap: Int) {
        guard let model,
              let expansion = model.expansion(ofFile: file),
              expansion.gaps.indices.contains(gap),
              expansion.revealed.indices.contains(gap) else { return }
        let before = expansion.revealed[gap]
        let anchor = keyboardContextRow.map { model.anchor(of: $0) }
        guard expandContext(amount, file: file, gap: gap) else { return }
        if let anchor {
            revealExpandedLines(inFile: file, gap: gap, before: before, anchor: anchor)
        }
    }

    /// Scrolls up when a keyboard or gap-control expansion inserted all of its
    /// new lines above the sticky header, keeping the anchored row on screen
    /// when possible.
    private func revealExpandedLines(inFile file: Int, gap: Int, before: DiffGapReveal?, anchor: DiffRowAnchor) {
        guard let before,
              let model = self.model,
              let expansion = model.expansion(ofFile: file),
              expansion.gaps.indices.contains(gap),
              expansion.revealed.indices.contains(gap) else { return }
        let gapInfo = expansion.gaps[gap]
        let after = expansion.revealed[gap]
        let newOffsets: Range<Int>
        if after.fromAbove > before.fromAbove {
            newOffsets = before.fromAbove..<(gapInfo.count - before.fromBelow)
        } else if after.fromBelow > before.fromBelow {
            newOffsets = (gapInfo.count - after.fromBelow)..<(gapInfo.count - before.fromBelow)
        } else {
            return
        }
        guard !newOffsets.isEmpty else { return }

        var firstNew: DiffRowPosition?
        var lastNew: DiffRowPosition?
        for index in 0..<model.rowCount(inFile: file) {
            let position = DiffRowPosition(file: file, row: index)
            guard case let .expandedContext(rowGap, offset) = model[position],
                  rowGap == gap, newOffsets.contains(offset) else { continue }
            if firstNew == nil { firstNew = position }
            lastNew = position
        }
        guard let firstNew, let lastNew else { return }

        let clip = scrollView.contentView.bounds
        let covered = stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
        let visibleTop = clip.minY + covered
        let revealedTop = model.offset(of: firstNew)
        let revealedBottom = model.offset(of: lastNew) + model.height(of: lastNew)
        guard revealedBottom <= visibleTop + 0.5 else { return }

        let visibleHeight = max(0, clip.height - covered)
        let previewHeight = max(model.metrics.lineHeight * 3, visibleHeight / 2)
        let revealHeight = revealedBottom - revealedTop
        var targetY = revealedBottom - covered - min(revealHeight, previewHeight)
        let maxForRevealed = model.offset(of: lastNew) - covered
        targetY = min(targetY, maxForRevealed)

        if let anchorRow = model.position(of: anchor) {
            let anchorBottom = model.offset(of: anchorRow) + model.height(of: anchorRow)
            let maxForAnchor = anchorBottom - clip.height
            if maxForAnchor <= maxForRevealed {
                targetY = max(targetY, maxForAnchor)
            }
        }
        let oldTop = clip.minY
        let cursorWasCurrent = hunkCursor.map { cursor in
            abs(cursor.offset - oldTop) <= 2
                || (cursor.row.row < model.rowCount(inFile: cursor.row.file)
                    && abs(model.offset(of: cursor.row) - model.metrics.fileHeaderHeight - oldTop) <= 2)
        } ?? false
        scrollClip(toY: clamped(targetY))
        if cursorWasCurrent {
            hunkCursor?.offset = scrollView.contentView.bounds.minY
        }
    }

    private func resetCurrentFileContext() {
        guard let file = currentFile else { return }
        resetContext(file: file)
    }

    /// The first row fully below the sticky header, including a gap control.
    private var keyboardContextRow: DiffRowPosition? {
        guard let model, model.fileCount > 0 else { return nil }
        let top = scrollView.contentView.bounds.minY
        let covered = stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
        var next = model.position(atOffset: top)
        while let row = next {
            if model.offset(of: row) >= top + covered { return row }
            next = model.position(after: row)
        }
        return DiffRowPosition(file: 0, row: 0)
    }

    // MARK: Files and hunks

    @objc public func showNextFile(_ sender: Any?) {
        guard let model, let current = currentFile, current + 1 < model.fileCount else { return }
        show(file: current + 1)
    }

    /// Goes to the top of the current file first, when part way down it.
    @objc public func showPreviousFile(_ sender: Any?) {
        guard let model, let current = currentFile else { return }
        let partWay = scrollView.contentView.bounds.minY > model.headerTop(current) + 0.5
        show(file: partWay ? current : max(0, current - 1))
    }

    @objc public func showNextHunk(_ sender: Any?) {
        showHunk(forward: true)
    }

    @objc public func showPreviousHunk(_ sender: Any?) {
        showHunk(forward: false)
    }

    private func showHunk(forward: Bool) {
        guard let model, model.fileCount > 0, let current = currentFile else { return }
        let top = scrollView.contentView.bounds.minY
        // Where a hunk's header sits below the file's own, held at the top.
        func offset(_ row: DiffRowPosition) -> CGFloat { model.offset(of: row) - model.metrics.fileHeaderHeight }
        // Near the end several hunks share one offset, so step from the last one shown.
        let last = hunkCursor.flatMap { cursor -> DiffRowPosition? in
            if abs(cursor.offset - top) <= 2 { return cursor.row }
            if cursor.row.row < model.rowCount(inFile: cursor.row.file),
               abs(offset(cursor.row) - top) <= 2 {
                return cursor.row
            }
            return nil
        }
        func isBeyond(_ row: DiffRowPosition) -> Bool {
            if let last {
                let order = (row.file, row.row)
                return forward ? order > (last.file, last.row) : order < (last.file, last.row)
            }
            return forward ? offset(row) > top + 0.5 : offset(row) < top - 0.5
        }
        // The current file may be one that cannot reach the top, so look from
        // the file that is really there.
        let start = last?.file ?? model.file(atOffset: top) ?? current
        let files = forward ? Array(start..<model.fileCount) : Array((0...start).reversed())
        for file in files {
            let rows = Array(0..<model.rowCount(inFile: file))
            for index in forward ? rows : rows.reversed() {
                let row = DiffRowPosition(file: file, row: index)
                guard case .hunkHeader = model[row], isBeyond(row) else { continue }
                let target = clamped(offset(row))
                request = (file, target)
                scrollClip(toY: target)
                hunkCursor = (row, target)
                return
            }
        }
    }

    public func clearPickedRange() {
        guard pickedRange != nil else { return }
        commitPickedRange(nil)
    }

    public override func cancelOperation(_ sender: Any?) {
        clearPickedRange()
    }

    private func address(in row: DiffRowPosition, side: DiffSide?) -> DiffLineAddress? {
        guard let model else { return nil }
        let fileID = model.diffFile(at: row.file).id
        if let side {
            let line = model.mode == .sideBySide
                ? model.line(at: row, side: side)
                : model.line(at: row, side: nil)
            return line?.address(in: fileID, side: side)
        }
        if model.mode == .sideBySide {
            for side in [DiffSide.new, .old] {
                if let line = model.line(at: row, side: side),
                   let address = line.address(in: fileID, side: side) { return address }
            }
            return nil
        }
        guard let line = model.line(at: row, side: nil) else { return nil }
        return line.address(in: fileID, side: line.kind == .deletion ? .old : .new)
    }

    private func currentLineAddress(side: DiffSide? = nil) -> DiffLineAddress? {
        guard let model, model.fileCount > 0 else { return nil }
        let top = scrollView.contentView.bounds.minY
        let covered = stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
        var next = model.position(atOffset: top)
        while let row = next {
            if model.offset(of: row) >= top + covered - 0.5,
               let address = address(in: row, side: side) {
                return address
            }
            next = model.position(after: row)
        }
        return nil
    }

    private func pickCurrentLine() {
        let side = pickedRange?.side
        guard let address = currentLineAddress(side: side) else { return }
        guard let range = DiffLineRange(first: address, last: address) else { return }
        commitPickedRange(range)
    }

    private func extendPickedRange() {
        guard let current = pickedRange else { return pickCurrentLine() }
        guard let address = currentLineAddress(side: current.side), address.file == current.file,
              let range = DiffLineRange(first: current.first, last: address) else { return }
        commitPickedRange(range)
    }

    private struct MarkKey: Comparable {
        let file: Int
        let line: Int
        let side: Int

        static func < (left: Self, right: Self) -> Bool {
            (left.file, left.line, left.side) < (right.file, right.line, right.side)
        }
    }

    private func markKey(_ address: DiffLineAddress, in model: DiffLayout) -> MarkKey? {
        guard let file = model.document.files.firstIndex(where: { $0.id == address.file }) else { return nil }
        return MarkKey(file: file, line: address.lineNumber, side: address.side == .old ? 0 : 1)
    }

    private func currentMarkKey(in model: DiffLayout) -> MarkKey? {
        if let markCursor, abs(markCursor.offset - scrollView.contentView.bounds.minY) <= 0.5 {
            return markKey(markCursor.address, in: model)
        }
        let top = scrollView.contentView.bounds.minY
        guard let row = model.position(atOffset: top) else { return nil }
        let side = pickedRange?.side
        if let address = address(in: row, side: side), let key = markKey(address, in: model) {
            return key
        }
        return MarkKey(file: row.file, line: 0, side: 0)
    }

    func showMark(forward: Bool) {
        guard let model, !marks.isEmpty else { return }
        let ordered = marks.compactMap { mark -> (key: MarkKey, address: DiffLineAddress)? in
            markKey(mark.address, in: model).map { ($0, mark.address) }
        }.sorted { $0.key < $1.key }
        guard !ordered.isEmpty else { return }
        let current = currentMarkKey(in: model)
        let target: (key: MarkKey, address: DiffLineAddress)?
        if forward {
            target = ordered.first { entry in current.map { entry.key > $0 } ?? true } ?? ordered.first
        } else {
            target = ordered.last { entry in current.map { entry.key < $0 } ?? true } ?? ordered.last
        }
        guard let target else { return }
        scroll(to: target.address)
        if let position = model.position(of: target.address) {
            markCursor = (target.address, clamped(model.offset(of: position) - model.metrics.fileHeaderHeight))
        }
    }

    // MARK: Scrolling

    private var lineHeight: CGFloat { model?.metrics.lineHeight ?? 0 }

    /// A viewport less the sticky header and one line of overlap.
    private var pageHeight: CGFloat {
        let used = (model?.metrics.fileHeaderHeight ?? 0) + lineHeight
        return max(lineHeight, scrollView.contentView.bounds.height - used)
    }

    private var columnStep: CGFloat { 8 * (model?.metrics.advance ?? 0) }

    private func scrollPage(forward: Bool) {
        scroll(by: CGPoint(x: 0, y: forward ? pageHeight : -pageHeight))
    }

    public override func moveUp(_ sender: Any?) { scroll(by: CGPoint(x: 0, y: -lineHeight)) }
    public override func moveDown(_ sender: Any?) { scroll(by: CGPoint(x: 0, y: lineHeight)) }
    public override func moveLeft(_ sender: Any?) { scroll(by: CGPoint(x: -columnStep, y: 0)) }
    public override func moveRight(_ sender: Any?) { scroll(by: CGPoint(x: columnStep, y: 0)) }
    public override func moveWordLeft(_ sender: Any?) { moveLeft(sender) }
    public override func moveWordRight(_ sender: Any?) { moveRight(sender) }
    public override func moveToLeftEndOfLine(_ sender: Any?) { scroll(by: CGPoint(x: -canvas.frame.width, y: 0)) }
    public override func moveToRightEndOfLine(_ sender: Any?) { scroll(by: CGPoint(x: canvas.frame.width, y: 0)) }
    public override func pageUp(_ sender: Any?) { scrollPage(forward: false) }
    public override func pageDown(_ sender: Any?) { scrollPage(forward: true) }
    public override func scrollPageUp(_ sender: Any?) { scrollPage(forward: false) }
    public override func scrollPageDown(_ sender: Any?) { scrollPage(forward: true) }

    public override func scrollToBeginningOfDocument(_ sender: Any?) {
        scroll(by: CGPoint(x: 0, y: -canvas.frame.height))
    }

    public override func scrollToEndOfDocument(_ sender: Any?) {
        scroll(by: CGPoint(x: 0, y: canvas.frame.height))
    }

    public override func moveToBeginningOfDocument(_ sender: Any?) { scrollToBeginningOfDocument(sender) }
    public override func moveToEndOfDocument(_ sender: Any?) { scrollToEndOfDocument(sender) }

    // MARK: Extending the selection

    public override func moveLeftAndModifySelection(_ sender: Any?) { extend(.character(forward: false)) }
    public override func moveRightAndModifySelection(_ sender: Any?) { extend(.character(forward: true)) }
    public override func moveUpAndModifySelection(_ sender: Any?) { extend(.lines(-1)) }
    public override func moveDownAndModifySelection(_ sender: Any?) { extend(.lines(1)) }
    public override func moveWordLeftAndModifySelection(_ sender: Any?) { extend(.word(forward: false)) }
    public override func moveWordRightAndModifySelection(_ sender: Any?) { extend(.word(forward: true)) }
    public override func pageUpAndModifySelection(_ sender: Any?) { extend(.lines(-pageLines)) }
    public override func pageDownAndModifySelection(_ sender: Any?) { extend(.lines(pageLines)) }

    public override func moveToLeftEndOfLineAndModifySelection(_ sender: Any?) {
        extend(.lineBoundary(forward: false))
    }

    public override func moveToRightEndOfLineAndModifySelection(_ sender: Any?) {
        extend(.lineBoundary(forward: true))
    }

    public override func moveToBeginningOfDocumentAndModifySelection(_ sender: Any?) {
        extend(.document(forward: false))
    }

    public override func moveToEndOfDocumentAndModifySelection(_ sender: Any?) {
        extend(.document(forward: true))
    }

    private var pageLines: Int { max(1, Int(pageHeight / max(1, lineHeight))) }

    private func extend(_ movement: DiffMovement) {
        guard let start = firstVisiblePosition else { return }
        canvas.moveSelectionHead(movement, from: start)
        if let selection = canvas.selection { reveal(selection.head, side: selection.side) }
    }

    /// The start of the first line fully in view, where a selection made with
    /// the keyboard alone begins. Side by side, that is in the new column unless
    /// only the old one has a line there.
    private var firstVisiblePosition: DiffSelection? {
        guard let model, model.fileCount > 0 else { return nil }
        let top = scrollView.contentView.bounds.minY
        var next = model.position(atOffset: top)
        let covered = stickyHeader.isHidden ? 0 : model.metrics.fileHeaderHeight
        let sides: [DiffSide?] = model.mode == .sideBySide ? [.new, .old] : [nil]
        while let row = next {
            if model.offset(of: row) >= top + covered,
               let side = sides.first(where: { model.line(at: row, side: $0) != nil }) {
                return DiffSelection(caret: DiffTextPosition(row: row, offset: 0), side: side)
            }
            next = model.position(after: row)
        }
        return DiffSelection(caret: model.documentStart, side: sides[0])
    }

    /// Scrolls only as far as it takes to show the caret clear of the sticky
    /// header and inside its column.
    private func reveal(_ position: DiffTextPosition, side: DiffSide?) {
        guard let model, let caret = canvas.caretRect(for: position, side: side) else { return }
        let clip = scrollView.contentView.bounds
        var delta = CGPoint.zero
        let top = clip.minY + model.metrics.fileHeaderHeight
        if caret.minY < top {
            delta.y = caret.minY - top
        } else if caret.maxY > clip.maxY {
            delta.y = caret.maxY - clip.maxY
        }
        if model.line(at: position.row, side: side) != nil {
            let column = model.column(side, inWidth: clip.width, file: position.row.file)
            let left = clip.minX + model.codeX(column)
            let right = clip.minX + column.maxX - model.metrics.advance
            if caret.minX < left {
                delta.x = caret.minX - left
            } else if caret.maxX > right {
                delta.x = caret.maxX - right
            }
        }
        if delta != .zero { scroll(by: delta) }
    }
}
