import AppKit
import Dispatch
import SwiftUI

/// Tracks whether execution is currently inside `AppIdleHostingView.layout()`
/// for the coordinator chat surface, for non-intrusive diagnostic counters.
@MainActor
enum AppIdleLayoutScope {
    fileprivate(set) static var chatLayoutDepth = 0
}

/// Counts actual AppKit work without publishing observed state. The generic
/// root identifies the two isolated panels without adding a SwiftUI input.
final class AppIdleHostingView<Content: View>: NSHostingView<Content> {
    private lazy var surface: String = {
        let name = String(describing: Content.self)
        if name.contains("HostedCoordinatorChatContent") { return "chat" }
        if name.contains("WorkersDetailView") { return "agents" }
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
        defer { if isChat { AppIdleLayoutScope.chatLayoutDepth -= 1 } }
        guard let probe = AppIdleMeasurement.active else {
            super.layout()
            return
        }
        probe.work["window_layout", default: 0] += 1
        measure("layout", probe: probe) { super.layout() }
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard let probe = AppIdleMeasurement.active else { return super.hitTest(point) }
        return measure("hit_test", probe: probe) { super.hitTest(point) }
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
