import XCTest
@testable import Boss

final class BoardApplyStageProbeTests: XCTestCase {
    /// The load probe reads the main thread's clock from the producer queue. A
    /// failed read is 0, which would look like a thread that never ran.
    @MainActor
    func testThreadCPUClockAdvancesAndIsReadableFromAnotherThread() async {
        let clock = ThreadCPUClock.current()
        let before = await Task.detached { clock.nanos() }.value
        var sum: UInt64 = 0
        for index in 0..<5_000_000 { sum &+= UInt64(index) }
        XCTAssertGreaterThan(sum, 0)
        let after = await Task.detached { clock.nanos() }.value
        XCTAssertGreaterThan(before, 0)
        XCTAssertGreaterThan(after, before)
    }

    @MainActor
    func testUnattributedWaitWinsDominantInputStage() {
        let probe = BoardApplyStageProbe(observedItemIDs: []) { _ in nil }
        probe.start()
        let start: UInt64 = 1_000_000_000
        let stageStart = start + 10_000_000
        let stageEnd = stageStart + 4_000_000
        let end = start + 300_000_000
        probe.beginMainStage("apply:work_tree", now: stageStart)
        probe.endMainStage(now: stageEnd)
        probe.recordInputProbe(sentNanos: start, startNanos: end, endNanos: end + 1_000_000, waitCPUNanos: 0)
        let summary = probe.formatSummaryLine(passed: true)
        XCTAssertTrue(summary.contains("slowest_input_stage=unattributed"), summary)
        XCTAssertTrue(summary.contains("unattributed=296.0"), summary)
        XCTAssertTrue(summary.contains("apply:work_tree=4.0"), summary)
    }
}
