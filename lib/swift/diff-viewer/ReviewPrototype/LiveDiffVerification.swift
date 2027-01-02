import AppKit
import DiffViewer
import SwiftUI

/// Measures event delivery and drawing separately, in a never-presented window.
/// A run-loop timer posts precise pixel wheel events to the main dispatch queue,
/// so blocking that queue cannot masquerade as a successful direct view call.
@MainActor
final class LiveDiffVerification {
    private static let pollInterval: TimeInterval = 0.05
    private static let settleDeadline: Duration = .seconds(30)
    private static let roundDeadline: Duration = .seconds(30)
    private static let eventCount = 60
    private static let totalRounds = 3

    let state: ReviewState
    let window: NSWindow
    let host: NSHostingView<ReviewScreen>
    var round = 0
    var valid = true
    var tick = 0
    var delivered = 0
    var roundFinished = false
    var started = ContinuousClock.now
    var eventMS: [Double] = []
    var latencyMS: [Double] = []
    var initial: CGFloat = 0
    var timer: Timer?
    var waitTimer: Timer?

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
        probe.waitUntilSettled(deadline: ContinuousClock.now + settleDeadline)
    }

    func waitUntilSettled(deadline: ContinuousClock.Instant) {
        let timer = Timer(timeInterval: Self.pollInterval, repeats: true) { _ in
            MainActor.assumeIsolated {
                self.host.layoutSubtreeIfNeeded()
                if let diff = Self.diffs(self.host).first {
                    _ = diff.bitmap(scale: 1)
                    if diff.isSettled {
                        self.waitTimer?.invalidate()
                        self.waitTimer = nil
                        self.begin()
                        return
                    }
                }
                if ContinuousClock.now >= deadline {
                    self.waitTimer?.invalidate()
                    self.waitTimer = nil
                    self.fail("Diff did not settle within \(Self.settleDeadline)")
                }
            }
        }
        waitTimer = timer
        RunLoop.main.add(timer, forMode: .common)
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
        roundFinished = false
        eventMS.removeAll()
        latencyMS.removeAll()
        initial = diff.scrollView.contentView.bounds.minY
        started = .now
        let deadlineTimer = Timer(timeInterval: Self.roundDeadline / .seconds(1), repeats: false) { _ in
            MainActor.assumeIsolated {
                guard !self.roundFinished else { return }
                self.timer?.invalidate()
                self.timer = nil
                self.waitTimer = nil
                self.fail("Round \(self.round + 1) delivered only \(self.delivered) of \(Self.eventCount) events within \(Self.roundDeadline)")
            }
        }
        waitTimer = deadlineTimer
        RunLoop.main.add(deadlineTimer, forMode: .common)
        timer = Timer(timeInterval: 1.0 / 120, repeats: true) { _ in
            MainActor.assumeIsolated {
                let posted = ContinuousClock.now
                DispatchQueue.main.async { self.deliver(posted: posted) }
                self.tick += 1
                if self.tick == Self.eventCount {
                    self.timer?.invalidate()
                    self.timer = nil
                }
            }
        }
        RunLoop.main.add(timer!, forMode: .common)
    }

    func deliver(posted: ContinuousClock.Instant) {
        guard !roundFinished else { return }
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
        if delivered == Self.eventCount {
            finish()
        }
    }

    func finish() {
        guard !roundFinished else { return }
        roundFinished = true
        timer?.invalidate()
        timer = nil
        waitTimer?.invalidate()
        waitTimer = nil
        guard let diff = Self.diffs(host).first else { fail("Diff disappeared") }
        let distance = diff.scrollView.contentView.bounds.minY - initial
        print("SCROLL: round=\(round + 1) posted=\(tick) delivered=\(delivered) elapsed_ms=\((ContinuousClock.now - started) / .milliseconds(1)) draw_event_ms=\(eventMS.reduce(0, +)) max_delivery_ms=\(latencyMS.max() ?? 0) distance_pt=\(distance)")
        valid = valid && delivered == Self.eventCount && abs(distance - 720) < 1 && diff.syntaxSpanBytes > 0
        round += 1
        if round < Self.totalRounds {
            DispatchQueue.main.async { self.beginRound() }
        } else {
            guard valid else { fail("Expected \(Self.eventCount) delivered events, 720 points, and coloured spans in every round") }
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
