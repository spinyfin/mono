import AppKit
import DiffModel

extension DiffNSView {
    func updateInlineContent() {
        let items = inlineContent.map(\.item)
        updateInlineEscapeMonitor()
        canvas.setInlineContent(inlineContent)
        if items != inlineItems {
            inlineItems = items
            if model != nil {
                // Content changes can add and remove rows in several files.
                mutateLayoutKeepingPlace { $0.setInlineItems(items) }
            }
        }
        scheduleInlineMissingReport()
    }

    private func updateInlineEscapeMonitor() {
        guard !inlineContent.isEmpty else {
            if let inlineEscapeMonitor {
                NSEvent.removeMonitor(inlineEscapeMonitor)
                self.inlineEscapeMonitor = nil
            }
            return
        }
        guard inlineEscapeMonitor == nil else { return }
        inlineEscapeMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            // The monitor is called on the main thread. Pass only Sendable
            // values into the actor-isolated check; NSEvent is not Sendable.
            let keyCode = event.keyCode
            let windowNumber = event.windowNumber
            let consume = MainActor.assumeIsolated {
                guard let self,
                      self.shouldConsumeInlineEscape(keyCode: keyCode, windowNumber: windowNumber)
                else { return false }
                self.window?.makeFirstResponder(self)
                return true
            }
            return consume ? nil : event
        }
    }

    package func shouldConsumeInlineEscape(_ event: NSEvent) -> Bool {
        shouldConsumeInlineEscape(keyCode: event.keyCode, windowNumber: event.windowNumber)
    }

    private func shouldConsumeInlineEscape(keyCode: UInt16, windowNumber: Int) -> Bool {
        guard keyCode == 53, window?.windowNumber == windowNumber, inlineContentHasFocus else { return false }
        if let input = window?.firstResponder as? NSTextInputClient, input.hasMarkedText() {
            return false
        }
        return true
    }

    package var inlineContentHasFocus: Bool {
        guard let responder = window?.firstResponder as? NSView else { return false }
        return canvas.inlineViews.values.contains { responder === $0 || responder.isDescendant(of: $0) }
    }

    func scheduleInlineMissingReport() {
        guard !inlineMissingReportScheduled else { return }
        inlineMissingReportScheduled = true
        Task { @MainActor [weak self] in
            guard let self else { return }
            self.inlineMissingReportScheduled = false
            self.reportMissingInlineContent()
        }
    }

    private func reportMissingInlineContent() {
        guard let model else { return }
        let supplied = Set(model.inlineItems.map(\.id))
        let missing = supplied.subtracting(model.validInlineIDs)
            .subtracting(model.unknownInlineIDs)
        guard missing != reportedInlineMissing else { return }
        let appeared = missing.subtracting(reportedInlineMissing)
        reportedInlineMissing = missing
        guard !appeared.isEmpty else { return }
        onInlineContentMissing?(appeared.sorted())
    }
}

private struct InlineMeasurementAnchor {
    let id: String
    let delta: CGFloat
    let withinItem: CGFloat
}

extension DiffNSView {
    private func focusedInlineItemID() -> String? {
        guard let responder = window?.firstResponder as? NSView else { return nil }
        return canvas.inlineViews.first { responder === $0.value || responder.isDescendant(of: $0.value) }?.key
    }

    private func inlineMeasurementAnchor(for clip: CGRect,
                                          covered: CGFloat) -> InlineMeasurementAnchor? {
        guard let model else { return nil }
        if let id = focusedInlineItemID(), let host = canvas.inlineViews[id], !host.isHidden,
           host.frame.maxY > clip.minY + covered, host.frame.minY < clip.maxY,
           let placement = model.inlinePlacement(for: id, visible: clip) {
            return InlineMeasurementAnchor(id: id, delta: placement.frame.minY - clip.minY,
                                            withinItem: 0)
        }
        let y = clip.minY + covered
        guard let position = model.position(atOffset: y),
              case .inlineContent = model[position] else { return nil }
        let placements = model.inlinePlacements(at: position, visible: clip)
        guard let placement = placements.first(where: { $0.frame.minY <= y && y < $0.frame.maxY })
            ?? placements.first(where: { $0.frame.maxY > y }) else { return nil }
        return InlineMeasurementAnchor(id: placement.id, delta: covered,
                                        withinItem: y - placement.frame.minY)
    }

    /// Applies sizes measured by the hosted views. Only the files holding
    /// those items have their height index rebuilt, and the row at the top of
    /// the view stays put, including when that row is the content itself.
    func applyInlineMeasurements(_ measurements: [DiffInlineMeasurement]) {
        guard var model else { return }
        let clip = scrollView.contentView.bounds
        let covered = canvas.coveredHeight
        let itemAnchor = inlineMeasurementAnchor(for: clip, covered: covered)
        let top = model.position(atOffset: clip.minY + covered)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let topAnchor = top.map { model.anchor(of: $0) }
        guard model.setInlineMetrics(measurements) else { return }
        self.model = model
        canvas.needsLayout = true
        reposition {
            updateGeometry()
            let oldY = scrollView.contentView.bounds.minY
            var anchored = false
            if let itemAnchor, let current = self.model,
               let placement = current.inlinePlacement(for: itemAnchor.id,
                                                       visible: scrollView.contentView.bounds) {
                scrollClip(toY: clamped(placement.frame.minY + itemAnchor.withinItem - itemAnchor.delta))
                anchored = true
            }
            if !anchored {
                guard let topAnchor, let inset, let current = self.model,
                      let position = current.position(of: topAnchor) else { return }
                scrollClip(toY: clamped(current.offset(of: position, keepingInset: inset,
                                                        coveredHeight: covered)))
            }
            let delta = scrollView.contentView.bounds.minY - oldY
            request?.offset += delta
            hunkCursor?.offset += delta
            modeAnchor?.offset += delta
        }
    }
}
