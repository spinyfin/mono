import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Selecting rows while the utility queue is stalled, as on a busy machine.
///
/// SwiftUI compares a view with its previous value (including through
/// `.equatable()`) using a per-type layout that it builds on the global utility
/// queue. Until that block runs it compares raw bytes instead, which reports
/// equal views as changed, so every model publish re-renders the whole
/// navigator and the work counts depend on how soon the queue was serviced.
/// `navigator_performance_test_shards` sets `AG_ASYNC_LAYOUTS=0` so every shard
/// builds layouts on first use; this test fails if that setting stops working.
///
/// Layouts are cached for the life of the process, so this scenario has its own
/// bundle: any test that ran first would hide the ordering it covers.
@MainActor
final class NavigatorPerformanceLayoutQueueTests: NavigatorPerformanceFixture {
    func testSelectionStaysBoundedWhileUtilityQueueIsStalled() async throws {
        let stall = UtilityQueueStall()
        defer { stall.end() }

        let model = largeBoardWithRedStateRows()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: WorkAreaProbe(model: model))
        window.contentView = host
        defer { window.contentView = nil }
        try await settle(model, host)
        model.setWorkViewMode(.navigator)
        model.setNavigatorSection(.ready, expanded: false)
        model.setNavigatorSection(.working, expanded: false)
        model.setNavigatorSection(.needsAttention, expanded: true)
        try await settle(model, host)
        // Every limit below is an upper bound, so rows must be on screen.
        let mounted = NavigatorWorkCounters.shared.drain()
        XCTAssertGreaterThan(mounted[.rowBody, default: 0], 0, "Red-state rows must be mounted")

        let redRows = model.navigatorSections.first { $0.section == .needsAttention }?.rows ?? []
        XCTAssertGreaterThanOrEqual(redRows.count, 6)
        let selection = try await measure("stalled_queue_select", model, host, redRows.prefix(6).map(\.id).map { id in
            { model.selectWorkCard(id); model.selectNavigatorRoot(id) }
        })
        XCTAssertFalse(stall.hasLeaked, "The utility queue must stay stalled for the whole measurement")
        assertNothingRescanned(selection, "stalled_queue_select")
        XCTAssertGreaterThan(selection[.rowComparison, default: 0], 0, "Rows must be compared with == while stalled")
        // One select changes the old and new row and the detail pane, nothing else.
        XCTAssertLessThanOrEqual(selection[.rowBody, default: 0], 2)
        XCTAssertLessThanOrEqual(selection[.detailBody, default: 0], 2)
    }
}

/// Parks every worker thread of the global utility queue so blocks submitted
/// later cannot start until `end()`. Parked threads wait; they use no CPU.
private final class UtilityQueueStall: @unchecked Sendable {
    /// Well above the number of threads libdispatch gives a global queue.
    private static let blockCount = 256
    private let gate = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var leaked = false

    init() {
        let gate = gate
        for _ in 0..<Self.blockCount {
            DispatchQueue.global(qos: .utility).async {
                gate.wait()
                gate.signal()
            }
        }
        DispatchQueue.global(qos: .utility).async { [weak self] in self?.markLeaked() }
    }

    /// True once a block queued behind the parked ones has started.
    var hasLeaked: Bool { lock.withLock { leaked } }

    func end() { gate.signal() }

    private func markLeaked() { lock.withLock { leaked = true } }
}
