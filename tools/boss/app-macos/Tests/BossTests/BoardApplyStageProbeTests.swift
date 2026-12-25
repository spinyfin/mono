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
}
