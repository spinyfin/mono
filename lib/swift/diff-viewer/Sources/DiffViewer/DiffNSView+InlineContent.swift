import AppKit
import DiffModel

private final class InlineKeyEventBox: @unchecked Sendable {
    let event: NSEvent

    init(_ event: NSEvent) {
        self.event = event
    }
}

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
            let box = InlineKeyEventBox(event)
            let consume = MainActor.assumeIsolated {
                guard let self, box.event.keyCode == 53, self.inlineContentHasFocus else { return false }
                self.window?.makeFirstResponder(self)
                return true
            }
            return consume ? nil : event
        }
    }

    private var inlineContentHasFocus: Bool {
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
        guard missing != reportedInlineMissing else { return }
        let appeared = missing.subtracting(reportedInlineMissing)
        reportedInlineMissing = missing
        guard !appeared.isEmpty else { return }
        onInlineContentMissing?(appeared.sorted())
    }

    /// Applies sizes measured by the hosted views. Only the files holding
    /// those items have their height index rebuilt, and the row at the top of
    /// the view stays put, including when that row is the content itself.
    func applyInlineMeasurements(_ measurements: [DiffInlineMeasurement]) {
        guard var model else { return }
        let clip = scrollView.contentView.bounds
        let top = model.position(atOffset: clip.minY + canvas.coveredHeight)
        let inset = top.map { model.offset(of: $0) - clip.minY }
        let covered = canvas.coveredHeight
        let topAnchor = top.map { model.anchor(of: $0) }
        guard model.setInlineMetrics(measurements) else { return }
        self.model = model
        canvas.needsLayout = true
        reposition {
            updateGeometry()
            guard let topAnchor, let inset, let current = self.model,
                  let position = current.position(of: topAnchor) else { return }
            let oldY = scrollView.contentView.bounds.minY
            scrollClip(toY: clamped(current.offset(of: position, keepingInset: inset,
                                                   coveredHeight: covered)))
            let delta = scrollView.contentView.bounds.minY - oldY
            request?.offset += delta
            hunkCursor?.offset += delta
            modeAnchor?.offset += delta
        }
    }
}
