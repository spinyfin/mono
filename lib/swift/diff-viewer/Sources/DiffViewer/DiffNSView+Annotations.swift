import AppKit
import DiffModel

/// Marked names from the keyboard. The actions can be sent from a host's menu
/// items up the responder chain.
extension DiffNSView {
    /// Moves to the next marked name, from the one the keyboard is on or else
    /// the top of the view, and scrolls it into view.
    @objc public func showNextAnnotation(_ sender: Any?) {
        stepAnnotation(forward: true)
    }

    @objc public func showPreviousAnnotation(_ sender: Any?) {
        stepAnnotation(forward: false)
    }

    /// Reports `activated` for the name the keyboard is on.
    @objc public func activateAnnotation(_ sender: Any?) {
        guard let focused = canvas.annotations.focused,
              let mark = orderedAnnotationMarks().first(where: { $0.index == focused }) else { return }
        performAnnotation(mark, by: .keyboard)
    }

    /// Takes the keys that act on marked names. None do while there are none.
    func handleAnnotationKey(_ characters: String) -> Bool {
        guard !canvas.annotations.isEmpty else { return false }
        switch characters {
        case "a": showNextAnnotation(nil)
        case "A": showPreviousAnnotation(nil)
        case "\r" where canvas.annotations.focused != nil: activateAnnotation(nil)
        case "\u{1b}" where canvas.annotations.focused != nil || canvas.annotations.reported:
            canvas.annotations.focused = nil
            canvas.needsDisplay = true
            canvas.dismissAnnotations(.cancelled)
        default: return false
        }
        return true
    }

    @discardableResult
    func performAnnotation(_ mark: DiffMark, by trigger: DiffAnnotationTrigger) -> Bool {
        flushDeferredWrapping()
        reveal(mark)
        guard let rect = canvas.visibleAnnotationRects(of: mark).first else { return false }
        canvas.activateAnnotation(mark, rect: rect, by: trigger)
        return true
    }

    /// Every mark the layout shows, in reading order. Costs one lookup for each
    /// annotation, and only when a key or action asks.
    private func orderedAnnotationMarks() -> [DiffMark] {
        guard let model else { return [] }
        let items = canvas.annotations.items
        let marks = items.indices.compactMap { index -> DiffMark? in
            let address = items[index].address
            guard let row = model.position(of: address) else { return nil }
            return DiffMark(index: index, row: row, side: model.mode == .sideBySide ? address.side : nil)
        }
        func key(_ mark: DiffMark) -> (Int, Int, Int, Int, Int) {
            (mark.row.file, mark.row.row, mark.side == .new ? 1 : 0, items[mark.index].range.lowerBound, mark.index)
        }
        return marks.sorted { key($0) < key($1) }
    }

    private func stepAnnotation(forward: Bool) {
        flushDeferredWrapping()
        guard let model else { return }
        let marks = orderedAnnotationMarks()
        let clip = scrollView.contentView.bounds
        let top = clip.minY + canvas.coveredHeight
        let current = marks.firstIndex { $0.index == canvas.annotations.focused }.flatMap { index in
            canvas.annotationRects(of: marks[index]).contains { $0.maxY > top && $0.minY < clip.maxY } ? index : nil
        }
        let candidates: [DiffMark] = if let current {
            forward ? Array(marks[(current + 1)...]) : marks[..<current].reversed()
        } else if forward {
            marks.filter { model.offset(of: $0.row) + model.height(of: $0.row) > top }
        } else {
            marks.filter { model.offset(of: $0.row) < clip.maxY }.reversed()
        }
        // A range past the drawn part of a line has nothing to go to.
        guard let mark = candidates.first(where: { !canvas.annotationRects(of: $0).isEmpty }) else { return }
        reveal(mark)
        canvas.annotations.focused = mark.index
        canvas.needsDisplay = true
    }

    /// Scrolls only as far as it takes to show the first fragment of a mark.
    private func reveal(_ mark: DiffMark) {
        guard let model, let rect = canvas.annotationRects(of: mark).first else { return }
        let clip = scrollView.contentView.bounds
        var delta = CGPoint.zero
        let top = clip.minY + model.metrics.fileHeaderHeight
        if rect.minY < top {
            delta.y = rect.minY - top
        } else if rect.maxY > clip.maxY {
            delta.y = rect.maxY - clip.maxY
        }
        if model.line(at: mark.row, side: mark.side).flatMap({
            model.wrapOffset(for: $0, side: mark.side, inFile: mark.row.file)
        }) == nil {
            let column = model.column(mark.side, inWidth: clip.width, file: mark.row.file)
            let left = clip.minX + model.codeX(column)
            let right = clip.minX + column.maxX - model.metrics.advance
            // The start of a name wider than the column wins.
            if rect.maxX > right { delta.x = rect.maxX - right }
            if rect.minX - delta.x < left { delta.x = rect.minX - left }
        }
        if delta != .zero { scroll(by: delta) }
    }
}
