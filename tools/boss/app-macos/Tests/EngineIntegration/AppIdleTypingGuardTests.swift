import XCTest
@testable import Boss

/// Proves what the typing budget in `AppIdleTests` still catches: extra
/// main-thread work and a blocked main thread fail it, on a quiet host and on a
/// saturated one, while contention alone does not.
@MainActor
final class AppIdleTypingGuardTests: XCTestCase {
    /// Long enough for several keys, short enough to keep the load brief.
    private static let seconds = 1.5
    private static let keyCPUMilliseconds: UInt64 = 70
    private static let blockedMilliseconds = 400

    func testOtherWorkOnEveryProcessorDoesNotFailTheBudget() async throws {
        try await withCoordinator { scenario in
            let typing = try await self.measure(scenario, contended: true)
            XCTAssertLessThanOrEqual(typing.p95Ms, IdleBudget.inputP95Milliseconds, typing.failureDetails)
            XCTAssertLessThanOrEqual(typing.maxMs, IdleBudget.inputMaxMilliseconds, typing.failureDetails)
        }
    }

    func testExtraMainThreadWorkFailsTheBudget() async throws {
        try await withCoordinator { scenario in
            for contended in [false, true] {
                let typing = try await self.measure(scenario, contended: contended) { _ in
                    Self.useCPU(milliseconds: Self.keyCPUMilliseconds)
                }
                XCTAssertGreaterThan(typing.p95Ms, IdleBudget.inputP95Milliseconds, typing.failureDetails)
            }
        }
    }

    func testABlockedMainThreadFailsTheBudgetWhileUsingLittleCPU() async throws {
        try await withCoordinator { scenario in
            for contended in [false, true] {
                let typing = try await self.measure(scenario, contended: contended) { key in
                    guard key == 0 else { return }
                    _ = DispatchSemaphore(value: 0).wait(timeout: .now() + .milliseconds(Self.blockedMilliseconds))
                }
                XCTAssertGreaterThan(typing.maxMs, IdleBudget.inputMaxMilliseconds, typing.failureDetails)
                let running = try XCTUnwrap(typing.runMs.first)
                let offCPU = try XCTUnwrap(typing.offCpuMs.first)
                XCTAssertLessThan(running, IdleBudget.inputMaxMilliseconds / 2, typing.failureDetails)
                XCTAssertGreaterThan(offCPU, IdleBudget.inputMaxMilliseconds, typing.failureDetails)
            }
        }
    }

    private func withCoordinator(_ body: (BossIdleScenario) async throws -> Void) async throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        try await scenario.show(.coordinator)
        try await body(scenario)
    }

    /// Measures exactly as the CI guard does, optionally with a spinning thread
    /// per processor: the contention that failed it before.
    private func measure(
        _ scenario: BossIdleScenario, contended: Bool,
        extraKeyWork: (@MainActor @Sendable (Int) -> Void)? = nil
    ) async throws -> AppIdleTypingSample {
        let hogs = CPUHogs(count: contended ? ProcessInfo.processInfo.activeProcessorCount : 0)
        defer { hogs.stop() }
        print("APPIDLE_GUARD test=\(name) cpu_hogs=\(hogs.count)")
        let realTime = try AppIdleRealTimeThread.unlessDisabled()
        defer { realTime?.restore() }
        let typing = try await scenario.measureTyping(seconds: Self.seconds, extraKeyWork: extraKeyWork)
        XCTAssertGreaterThan(typing.inputs, 1, typing.failureDetails)
        return typing
    }

    private static func useCPU(milliseconds: UInt64) {
        let end = clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) + milliseconds * 1_000_000
        while clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) < end {}
    }
}
