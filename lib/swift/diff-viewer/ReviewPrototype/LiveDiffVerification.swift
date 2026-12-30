import AppKit
import DiffViewer
import SwiftUI

/// Measures event delivery and drawing separately, in a never-presented window.
/// A run-loop timer posts precise pixel wheel events to the main dispatch queue,
/// so blocking that queue cannot masquerade as a successful direct view call.
@MainActor
final class LiveDiffVerification {
    let state: ReviewState
    let window: NSWindow
    let host: NSHostingView<ReviewScreen>
    var round = 0
    var valid = true
    var tick = 0
    var delivered = 0
    var started = ContinuousClock.now
    var eventMS: [Double] = []
    var latencyMS: [Double] = []
    var initial: CGFloat = 0
    var timer: Timer?

    init(state: ReviewState) {
        self.state = state
        state.design = .follow
        state.chooseSample(2)
        state.open(1)
        state.depth = .fullDiff
        let size = NSSize(width: 1440, height: 1000)
        window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                          styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        host = NSHostingView(rootView: ReviewScreen(state: state))
        host.frame = NSRect(origin: .zero, size: size)
        window.contentView = host
    }

    static func start(state: ReviewState) {
        let probe = LiveDiffVerification(state: state)
        Timer.scheduledTimer(withTimeInterval: 3, repeats: false) { _ in
            MainActor.assumeIsolated { probe.begin() }
        }
    }

    func begin() {
        host.layoutSubtreeIfNeeded()
        guard let diff = Self.diffs(host).first else { fail("No live diff") }
        _ = diff.bitmap(scale: 1)
        print("SCROLL: host=\(ProcessInfo.processInfo.hostName) settled=\(diff.isSettled) spans=\(diff.syntaxSpanBytes) viewport=\(diff.bounds.size)")
        beginRound()
    }

    func beginRound() {
        guard let diff = Self.diffs(host).first else { fail("No live diff") }
        diff.scroll(by: CGPoint(x: 0, y: -diff.scrollView.contentView.bounds.minY))
        _ = diff.bitmap(scale: 1)
        tick = 0
        delivered = 0
        eventMS.removeAll()
        latencyMS.removeAll()
        initial = diff.scrollView.contentView.bounds.minY
        started = .now
        timer = Timer(timeInterval: 1.0 / 120, repeats: true) { _ in
            MainActor.assumeIsolated {
                let posted = ContinuousClock.now
                DispatchQueue.main.async { self.deliver(posted: posted) }
                self.tick += 1
                if self.tick == 60 {
                    self.timer?.invalidate()
                    Timer.scheduledTimer(withTimeInterval: 0.3, repeats: false) { _ in
                        MainActor.assumeIsolated { self.finish() }
                    }
                }
            }
        }
        RunLoop.main.add(timer!, forMode: .common)
    }

    func deliver(posted: ContinuousClock.Instant) {
        guard let diff = Self.diffs(host).first else { fail("Diff disappeared") }
        let point = diff.convert(NSPoint(x: diff.bounds.midX, y: diff.bounds.midY), to: diff.superview)
        guard let target = diff.hitTest(point),
              let cg = CGEvent(scrollWheelEvent2Source: nil, units: .pixel,
                               wheelCount: 1, wheel1: -12, wheel2: 0, wheel3: 0) else { fail("No scroll target") }
        cg.timestamp = UInt64(ProcessInfo.processInfo.systemUptime * 1_000_000_000)
        guard let event = NSEvent(cgEvent: cg), event.hasPreciseScrollingDeltas else { fail("Not a precise wheel event") }
        // Unordered windows cannot participate in WindowServer gesture routing;
        // use unphased precise deltas through the real hit-tested responder.
        let start = ContinuousClock.now
        latencyMS.append((start - posted) / .milliseconds(1))
        target.scrollWheel(with: event)
        _ = diff.bitmap(scale: 1)
        eventMS.append((ContinuousClock.now - start) / .milliseconds(1))
        delivered += 1
    }

    func finish() {
        guard let diff = Self.diffs(host).first else { fail("Diff disappeared") }
        let distance = diff.scrollView.contentView.bounds.minY - initial
        print("SCROLL: round=\(round + 1) posted=\(tick) delivered=\(delivered) elapsed_ms=\((ContinuousClock.now - started) / .milliseconds(1)) draw_event_ms=\(eventMS.reduce(0, +)) max_delivery_ms=\(latencyMS.max() ?? 0) distance_pt=\(distance)")
        valid = valid && delivered == 60 && abs(distance - 720) < 1 && diff.syntaxSpanBytes > 0
        round += 1
        if round < 3 {
            Timer.scheduledTimer(withTimeInterval: 0.3, repeats: false) { _ in
                MainActor.assumeIsolated { self.beginRound() }
            }
        } else {
            guard valid else { fail("Expected 60 delivered events, 720 points, and coloured spans in every round") }
            exit(0)
        }
    }

    static func diffs(_ view: NSView) -> [DiffNSView] {
        (view as? DiffNSView).map { [$0] } ?? view.subviews.flatMap(diffs)
    }

    func fail(_ message: String) -> Never {
        FileHandle.standardError.write(Data("Live diff verification: \(message)\n".utf8))
        exit(1)
    }
}
