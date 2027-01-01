import AppKit
import DiffModel

package struct DiffInlineMeasurement: Equatable {
    let id: String
    let height: CGFloat
    let naturalWidth: CGFloat
}

extension DiffCanvasView {
    func setInlineContent(_ descriptors: [DiffInlineContent]) {
        var byID: [String: DiffInlineContent] = [:]
        for descriptor in descriptors where byID[descriptor.id] == nil {
            byID[descriptor.id] = descriptor
        }
        inlineDescriptors = byID
        for (id, view) in inlineViews where byID[id] == nil {
            view.removeFromSuperview()
            inlineViews.removeValue(forKey: id)
        }
        for (id, descriptor) in byID {
            inlineViews[id]?.update(descriptor: descriptor)
        }
        needsLayout = true
        needsDisplay = true
    }

    private func hasFocus(_ host: NSView) -> Bool {
        guard let responder = window?.firstResponder as? NSView else { return false }
        return responder === host || responder.isDescendant(of: host)
    }

    private func makeInlineHost(_ id: String) -> DiffInlineContentHostView? {
        guard let descriptor = inlineDescriptors[id] else { return nil }
        let host = DiffInlineContentHostView(descriptor: descriptor)
        host.onNeedsLayout = { [weak self] in
            self?.inlineLayoutPending = true
            self?.needsLayout = true
        }
        inlineViews[id] = host
        addSubview(host)
        return host
    }

    private func measure(_ host: DiffInlineContentHostView,
                         for placement: DiffInlinePlacement) -> DiffInlineMeasurement? {
        let measurement = host.measure(width: placement.frame.width,
                                       includeNaturalWidth: layoutModel?.mode == .sideBySide)
        var frame = placement.frame
        frame.size.height = measurement.height
        host.frame = frame
        host.isHidden = false
        // The layout is the source of truth for what it has already been told.
        // A new document can have no entry while this host still has its old
        // measurement, so the height must be reported again.
        guard layoutModel?.inlineHeights[placement.id] != measurement.height
                || layoutModel?.inlineNaturalWidths[placement.id] != measurement.naturalWidth else {
            return nil
        }
        return DiffInlineMeasurement(id: placement.id, height: measurement.height,
                                     naturalWidth: measurement.naturalWidth)
    }

    private func needsMeasurement(_ host: DiffInlineContentHostView,
                                  for placement: DiffInlinePlacement,
                                  includeHidden: Bool = true) -> Bool {
        if host.needsRemeasure || host.lastMeasuredWidth != placement.frame.width {
            return true
        }
        if includeHidden, host.isHidden { return true }
        if layoutModel?.inlineHeights[placement.id] == nil { return true }
        if layoutModel?.mode == .sideBySide {
            return host.needsNaturalWidthMeasurement
                || layoutModel?.inlineNaturalWidths[placement.id] == nil
        }
        return false
    }

    private func place(_ placement: DiffInlinePlacement) -> DiffInlineMeasurement? {
        guard let host = inlineViews[placement.id] ?? makeInlineHost(placement.id) else { return nil }
        guard needsMeasurement(host, for: placement) else {
            host.frame = placement.frame
            host.isHidden = false
            return nil
        }
        return measure(host, for: placement)
    }

    /// Hides hosted views without throwing away their editing state. A document
    /// assigned next gets a fresh layout with no measured heights, so each
    /// host must report its size again.
    func hideInlineContentForMissingLayout() {
        for host in inlineViews.values {
            host.isHidden = true
            host.markNeedsRemeasure()
        }
        inlineLayoutPending = false
    }

    func layoutInlineContent() {
        guard let layoutModel else {
            hideInlineContentForMissingLayout()
            return
        }
        guard !inlineDescriptors.isEmpty else { return }
        let visible = enclosingScrollView?.documentVisibleRect ?? bounds
        // Prepare one screen beyond the viewport so fast scrolling does not
        // have to build a text field in the same frame it is first seen.
        let overscan = visible.insetBy(dx: 0, dy: -max(visible.height, 1))
        var measured: [DiffInlineMeasurement] = []
        var placedNow: Set<String> = []
        var next = layoutModel.position(atOffset: max(0, overscan.minY))
        while let position = next {
            if layoutModel.offset(of: position) >= overscan.maxY { break }
            if case .inlineContent = layoutModel[position] {
                for placement in layoutModel.inlinePlacements(at: position, visible: visible) {
                    if let update = place(placement) { measured.append(update) }
                    placedNow.insert(placement.id)
                }
            }
            next = layoutModel.position(after: position)
        }
        let placed = layoutModel.placedInlineIDs
        for (id, host) in inlineViews {
            guard inlineDescriptors[id] != nil, placed.contains(id) else {
                host.isHidden = true
                continue
            }
            guard !placedNow.contains(id) else { continue }
            guard let placement = layoutModel.inlinePlacement(for: id, visible: visible) else { continue }
            let focused = hasFocus(host)
            if needsMeasurement(host, for: placement, includeHidden: false) {
                // Already created: keep its measured height current even while
                // it is outside the overscan, so a streamed answer does not
                // wait for the reader to scroll back before the scroll
                // geometry is right.
                if let update = measure(host, for: placement) { measured.append(update) }
            } else {
                host.frame = placement.frame
            }
            // Off-screen content is hidden so it leaves the keyboard focus
            // loop. A view being typed in is kept, wherever it has scrolled.
            host.isHidden = !focused
        }
        if !measured.isEmpty {
            onInlineMeasurements?(measured)
            inlineLayoutPending = true
            DispatchQueue.main.async { [weak self] in
                self?.needsLayout = true
            }
        } else {
            inlineLayoutPending = false
        }
    }

    package override func layout() {
        super.layout()
        layoutInlineContent()
    }

    package func inlineContentHost(_ id: String) -> NSView? {
        inlineViews[id]
    }

    /// Re-measures one hosted AppKit view whose intrinsic or constraint-driven
    /// size changed without a frame change.
    func invalidateInlineContent(_ id: String) {
        guard let host = inlineViews[id] else { return }
        host.invalidateMeasurement()
    }
}
