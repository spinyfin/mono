import AppKit
import DiffModel

/// What a mode switch keeps at the top of the view.
struct DiffTopAnchor {
    let row: DiffRowAnchor
    /// From the top of the view down to the row, negative when partly above it.
    let inset: CGFloat
    let coveredHeight: CGFloat
    /// Where the switch left the view, to tell whether it has scrolled since.
    var offset: CGFloat
}

extension DiffNSView {
    /// Lays the document out again, keeping the top line and the collapsed
    /// files. A selection belongs to the old layout's columns and is dropped.
    func changeMode() {
        guard let old = model else { return }
        canvas.dismissAnnotations(.modeChanged)
        let clip = scrollView.contentView.bounds
        var kept = modeAnchor
        // Until the view scrolls, switching back returns to exactly the same
        // line, even where the other mode shows several lines on its row or
        // cannot scroll it to the top.
        if kept.map({ abs($0.offset - clip.minY) > 0.5 }) ?? true {
            // The first row the sticky header leaves in sight.
            kept = old.position(atOffset: clip.minY + canvas.coveredHeight).map {
                DiffTopAnchor(row: old.anchor(of: $0), inset: old.offset(of: $0) - clip.minY,
                              coveredHeight: canvas.coveredHeight, offset: clip.minY)
            }
        }

        let layout = old.rebuilt(metrics: old.metrics, mode: mode)
        canvas.cache.removeAll()
        canvas.endDrag()
        canvas.selection = nil
        hunkCursor = nil
        model = layout
        canvas.resetAccessibility()
        reposition {
            updateGeometry()
            var offset = clip.minY
            if let kept, let position = layout.position(of: kept.row) {
                offset = layout.offset(of: position, keepingInset: kept.inset, coveredHeight: kept.coveredHeight)
            }
            offset = clamped(offset)
            // A file asked for stays the current one.
            if let request { self.request = (request.file, offset) }
            // The narrower columns scroll further sideways than a single one.
            let x = min(clip.minX, max(0, canvas.frame.width - clip.width))
            scroll(by: CGPoint(x: x - clip.minX, y: offset - scrollView.contentView.bounds.minY))
            updateStickyHeader()
            modeAnchor = kept
            modeAnchor?.offset = offset
        }
    }
}
