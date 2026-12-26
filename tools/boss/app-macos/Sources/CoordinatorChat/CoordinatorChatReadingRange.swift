import AppKit

/// Keeps an unpinned reading point reachable while lazy height estimates shrink.
/// Only the additional bottom inset is owned here; existing insets are retained.
@MainActor
final class CoordinatorChatReadingRange {
    private weak var scroll: NSScrollView?
    private var baselineBottom: CGFloat?
    private var appliedBottom: CGFloat?
    private(set) var isAdjusting = false

    func attach(_ scroll: NSScrollView?) {
        guard self.scroll !== scroll else { return }
        clear()
        self.scroll = scroll
    }

    func ensureReachable(_ targetY: CGFloat) {
        guard !isAdjusting, let scroll, let document = scroll.documentView else { return }
        let current = scroll.contentInsets.bottom
        // A separate inset writer supersedes our previous adjustment.
        if let appliedBottom, abs(current - appliedBottom) >= 0.5 {
            baselineBottom = nil
            self.appliedBottom = nil
        }
        let baseline = baselineBottom ?? current
        let naturalMaximum = document.frame.height + baseline - scroll.contentView.bounds.height
        let point = min(document.frame.height, max(0, targetY))
        let extra = point >= 0.5 ? max(0, point - naturalMaximum) : 0
        let desired = baseline + (extra >= 0.5 ? extra : 0)
        baselineBottom = extra >= 0.5 ? baseline : nil
        appliedBottom = extra >= 0.5 ? desired : nil
        writeBottom(desired)
    }

    func clear() {
        let baseline = baselineBottom
        let applied = appliedBottom
        baselineBottom = nil
        appliedBottom = nil
        if let scroll, let baseline, let applied,
           abs(scroll.contentInsets.bottom - applied) < 0.5 {
            writeBottom(baseline)
        }
    }

    private func writeBottom(_ bottom: CGFloat) {
        guard let scroll, abs(scroll.contentInsets.bottom - bottom) >= 0.5 else { return }
        isAdjusting = true
        defer { isAdjusting = false }
        var insets = scroll.contentInsets
        insets.bottom = bottom
        scroll.contentInsets = insets
        scroll.reflectScrolledClipView(scroll.contentView)
    }
}
