import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Rows in the coordinator transcript must never be drawn over each other,
/// including rows that reach their final height only after they were first
/// laid out (Textual markdown fills in after its first pass, and tables
/// measure their width asynchronously).
@MainActor
final class CoordinatorChatRowOverlapTests: XCTestCase {
    private typealias Fixture = CoordinatorChatGrowingRowsFixture

    /// Replies stream in and finish at the tail one run-loop tick apart while
    /// the panel follows them, then a tool call and a pending send follow.
    /// Before the fix, a finished reply grew past the end of its lazy run and
    /// the streaming reply and the pending send were drawn on top of it.
    func testTailRowsDoNotOverlapWhileRepliesGrow() throws {
        let panel = try HostedPanel()
        defer { panel.close() }
        var failures: [String] = []
        for step in Fixture.liveSteps() {
            step.apply(panel.model)
            if step.isDelta {
                // One tick: streamed chunks arrive faster than the panel settles.
                RunLoop.current.run(until: Date().addingTimeInterval(0.03))
            } else {
                panel.settle()
            }
            panel.checkNoOverlap(after: step.label, failures: &failures)
        }
        panel.settle()
        panel.checkNoOverlap(after: "settling", failures: &failures)
        XCTAssertTrue(panel.observedGrowth, "A mounted row must grow after its initial layout")
        XCTAssertEqual(failures, [])
        XCTAssertGreaterThan(panel.checkedPairs, 0, "The repro must compare visible rows")
    }

    func testRowsDoNotOverlapWhenRowsArriveWhileScrolledUp() throws {
        let panel = try HostedPanel()
        defer { panel.close() }
        for _ in 0..<6 {
            try panel.scroll(by: 400)
        }
        var failures: [String] = []
        for (index, step) in Fixture.liveSteps(turns: 2).enumerated() {
            step.apply(panel.model)
            panel.settle()
            panel.checkNoOverlap(after: step.label, failures: &failures)
            try panel.scroll(by: index % 2 == 0 ? 900 : -300)
            panel.checkNoOverlap(after: "scrolling after \(step.label)", failures: &failures)
        }
        XCTAssertEqual(failures, [])
        XCTAssertGreaterThan(panel.checkedPairs, 0, "The repro must compare visible rows")
    }

    func testRowsDoNotOverlapScrollingThroughLongSession() throws {
        let panel = try HostedPanel()
        defer { panel.close() }
        var failures: [String] = []
        for step in 0..<60 {
            try panel.scroll(by: 500)
            panel.checkNoOverlap(after: "scrolling up \(step)", failures: &failures)
        }
        for step in 0..<20 {
            try panel.scroll(by: -900)
            panel.checkNoOverlap(after: "scrolling down \(step)", failures: &failures)
        }
        XCTAssertEqual(failures, [])
        XCTAssertGreaterThan(panel.checkedPairs, 0, "The repro must compare visible rows")
    }
}

@MainActor
private final class HostedPanel {
    let model = CoordinatorChatGrowingRowsFixture.model()
    let probe = CoordinatorChatRenderProbe()
    let host: NSView
    let window: NSWindow
    let scrollView: NSScrollView
    private(set) var checkedPairs = 0
    private(set) var observedGrowth = false
    private var initialHeights: [String: CGFloat] = [:]

    init() throws {
        print("Row layout runtime: \(ProcessInfo.processInfo.operatingSystemVersionString)")
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 460, height: 640),
                          styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        self.host = host
        for _ in 0..<5 {
            Self.settle(host)
        }
        scrollView = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
    }

    func close() {
        window.contentView = nil
    }

    func settle() {
        Self.settle(host)
    }

    func scroll(by delta: Int32) throws {
        try CoordinatorChatPerformanceFixture.scroll(scrollView, delta: delta)
        settle()
    }

    /// Fails when two consecutive rows that are both on screen intersect, or
    /// when an on-screen row of a lazy run lies outside the run's own frame:
    /// the panel places whatever follows the run from that frame, so a row
    /// outside it is drawn under the next one. Rows off screen are skipped: a
    /// lazy row that is not realized keeps the last frame it reported.
    func checkNoOverlap(after label: String, failures: inout [String]) {
        let visible = scrollView.documentVisibleRect
        for (id, frame) in probe.rowFrames where id.hasPrefix("streaming-") {
            if let initial = initialHeights[id] {
                observedGrowth = observedGrowth || frame.height > initial + 1
            } else {
                initialHeights[id] = frame.height
            }
        }
        for segment in CoordinatorChatTimelineSegment.segments(of: model.timelineEntries) {
            guard case let .lazy(entries, _, _) = segment, let run = probe.rowFrames[segment.id] else { continue }
            for entry in entries {
                guard let row = probe.rowFrames[entry.id], row.intersects(visible),
                      row.minY < run.minY - 1 || row.maxY > run.maxY + 1 else { continue }
                failures.append("after \(label): \(entry.id) (\(row.minY)...\(row.maxY)) is outside its lazy run "
                    + "(\(run.minY)...\(run.maxY))")
                snapshot(named: "overlap-\(failures.count)")
                return
            }
        }
        var ids = model.timelineEntries.map(\.id)
        if let streaming = model.streamingDisplay {
            ids.append("streaming-\(streaming.itemId)")
        }
        ids += model.outgoing.map { "outgoing-\($0.clientMessageId)" }
        let shown = ids.compactMap { id in probe.rowFrames[id].map { (id: id, frame: $0) } }
            .filter { $0.frame.intersects(visible) }
        checkedPairs += max(0, shown.count - 1)
        for (above, below) in zip(shown, shown.dropFirst()) where below.frame.minY < above.frame.maxY - 1 {
            failures.append("after \(label): \(below.id) starts at \(below.frame.minY), inside \(above.id) "
                + "(\(above.frame.minY)...\(above.frame.maxY))")
            snapshot(named: "overlap-\(failures.count)")
            return
        }
    }

    private func snapshot(named name: String) {
        guard let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"],
              let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) else { return }
        host.cacheDisplay(in: host.bounds, to: bitmap)
        try? bitmap.representation(using: .png, properties: [:])?
            .write(to: URL(fileURLWithPath: directory).appendingPathComponent("\(name).png"))
    }

    private static func settle(_ host: NSView) {
        for _ in 0..<10 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }
}
