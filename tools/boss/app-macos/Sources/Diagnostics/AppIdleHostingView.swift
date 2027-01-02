import AppKit
import Dispatch
import SwiftUI

/// Tracks whether execution is currently inside `AppIdleHostingView.layout()`
/// for the coordinator chat surface, for non-intrusive diagnostic counters.
@MainActor
enum AppIdleLayoutScope {
    fileprivate(set) static var chatLayoutDepth = 0
}

@MainActor
protocol CoordinatorChatPreDrawHost: AnyObject {
    var onDidFinishChatLayout: (@MainActor () -> Void)? { get set }
    var onDidPrepareForDrawing: (@MainActor () -> Void)? { get set }
}

/// Counts actual AppKit work without publishing observed state. The generic
/// root identifies the two isolated panels without adding a SwiftUI input.
final class AppIdleHostingView<Content: View>: NSHostingView<Content>, CoordinatorChatPreDrawHost {
    /// Cached intrinsic height for `ParentSizedPanel(intrinsicHeight: true)` so
    /// keystrokes and window-key transitions do not re-query `fittingSize`.
    var lastReportedHeight: CGFloat = 0
    var onDidFinishChatLayout: (@MainActor () -> Void)?
    var onDidPrepareForDrawing: (@MainActor () -> Void)?
    private var isPreparingDraw = false
    private var isReconcilingPostLayout = false
    private var lastLaidOutKeyWindow: Bool?
    private var keyWindowCatchUpScheduled = false

    private lazy var surface: String = {
        let name = String(describing: Content.self)
        if name.contains("HostedCoordinatorChatContent") { return "chat" }
        if name.contains("HostedCoordinatorChatChrome") { return "composer" }
        if name.contains("WorkersDetailView") { return "agents" }
        if name.contains("StyledWorkBoard") { return "board" }
        if name.contains("HostedWorkSidebar") { return "sidebar" }
        return "window"
    }()

    override var needsLayout: Bool {
        didSet {
            guard let probe = AppIdleMeasurement.active, needsLayout else { return }
            let key = "\(surface)_needs_layout"
            probe.work[key, default: 0] += 1
            // Capture addresses only; resolve symbols after the interval.
            probe.recordInvalidation(key)
        }
    }

    override func setFrameSize(_ newSize: NSSize) {
        if newSize != frame.size {
            AppIdleMeasurement.active?.work["\(surface)_frame_change", default: 0] += 1
        }
        super.setFrameSize(newSize)
    }

    override func layout() {
        let isChat = surface == "chat"
        if isChat { AppIdleLayoutScope.chatLayoutDepth += 1 }
        if shouldDeferKeyWindowLayout() {
            if isChat { AppIdleLayoutScope.chatLayoutDepth -= 1 }
            scheduleKeyWindowLayoutCatchUp()
            AppIdleMeasurement.active?.work["\(surface)_key_layout_deferred", default: 0] += 1
            return
        }
        lastLaidOutKeyWindow = window?.isKeyWindow
        if let probe = AppIdleMeasurement.active {
            if surface == "window" {
                probe.work["window_layout", default: 0] += 1
            }
            measure("layout", probe: probe) { super.layout() }
        } else {
            super.layout()
        }
        if isChat {
            AppIdleLayoutScope.chatLayoutDepth -= 1
            if AppIdleLayoutScope.chatLayoutDepth == 0, !isReconcilingPostLayout, !isPreparingDraw {
                isReconcilingPostLayout = true
                defer { isReconcilingPostLayout = false }
                onDidFinishChatLayout?()
            }
        }
    }

    private func shouldDeferKeyWindowLayout() -> Bool {
        guard let window, let last = lastLaidOutKeyWindow else { return false }
        return window.isKeyWindow != last
    }

    private func scheduleKeyWindowLayoutCatchUp() {
        guard !keyWindowCatchUpScheduled else { return }
        keyWindowCatchUpScheduled = true
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.keyWindowCatchUpScheduled = false
            self.lastLaidOutKeyWindow = self.window?.isKeyWindow
            self.needsLayout = true
            self.layoutSubtreeIfNeeded()
        }
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard let probe = AppIdleMeasurement.active else { return super.hitTest(point) }
        return measure("hit_test", probe: probe) { super.hitTest(point) }
    }

    override func viewWillDraw() {
        super.viewWillDraw()
        guard surface == "chat", !isPreparingDraw else { return }
        isPreparingDraw = true
        defer { isPreparingDraw = false }
        layoutSubtreeIfNeeded()
        onDidPrepareForDrawing?()
    }

    private func measure<Result>(_ operation: String, probe: AppIdleMeasurement, body: () -> Result) -> Result {
        let key = "\(surface)_\(operation)"
        probe.work[key + "_count", default: 0] += 1
        let wallStart = DispatchTime.now().uptimeNanoseconds
        let start = try? AppIdleMeasurement.cpuSeconds()
        let result = body()
        let wallMs = Double(DispatchTime.now().uptimeNanoseconds - wallStart) / 1_000_000
        let elapsed = AppIdleThreadCPU.milliseconds(from: start, to: try? AppIdleMeasurement.cpuSeconds())
        probe.durations[key + "_ms", default: 0] += wallMs
        probe.recordMaximum(key + "_max_ms", wallMs)
        if elapsed >= 0 {
            probe.durations[key + "_cpu_ms", default: 0] += elapsed
            probe.recordMaximum(key + "_max_cpu_ms", elapsed)
        }
        if surface == "chat", operation == "layout" {
            probe.recordChatLayoutPass(wallMs: wallMs, cpuMs: elapsed)
        }
        return result
    }
}
