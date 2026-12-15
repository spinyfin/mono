import CryptoKit
import Darwin
import Foundation
import SwiftUI
import XCTest
@testable import Boss

final class EngineLockRecoveryTests: XCTestCase {
    func testLockHeldByHealthyCompatibleEngineAdoptsAndConnects() throws {
        let fixture = try Fixture()
        let launchCount = Counter()
        let logs = LogRecorder()
        let states = StateRecorder()
        let adoptionLogged = expectation(description: "adopted healthy compatible lock holder logged")

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                launchCount.increment()
                // Simulate the competing engine binding the socket with a
                // compatible version right as our launch fails on the lock.
                fixture.socketControl.setReachable(true)
                throw NSError(
                    domain: "Boss.EngineProcessController",
                    code: 1,
                    userInfo: [
                        NSLocalizedDescriptionKey:
                            "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679 (\(fixture.paths.pidPath).lock)"
                    ]
                )
            }
        )
        defer { controller.stop() }

        controller.onOutputLine = { line in
            logs.append(line)
            if line.contains("adopted healthy compatible lock holder") {
                adoptionLogged.fulfill()
            }
        }
        controller.onSupervisionStateChange = { state in
            states.append(state)
        }

        try controller.start()
        wait(for: [adoptionLogged], timeout: 2.0)

        XCTAssertEqual(launchCount.value, 1)
        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
        XCTAssertTrue(states.all.allSatisfy { $0 == .running }, "unexpected failure states: \(states.all)")
        XCTAssertTrue(
            logs.lines.contains { $0.contains("[engine version-check ok]") },
            "expected version-check ok log in \(logs.lines)"
        )
    }

    func testLockHeldByUnreachableProcessRetriesWithBackoffThenGivesUp() throws {
        let fixture = try Fixture()
        let launchCount = Counter()
        let logs = LogRecorder()
        let states = StateRecorder()
        let gaveUpExpectation = expectation(description: "supervision gave up after retries")

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                launchCount.increment()
                throw NSError(
                    domain: "Boss.EngineProcessController",
                    code: 1,
                    userInfo: [
                        NSLocalizedDescriptionKey:
                            "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
                    ]
                )
            }
        )
        defer { controller.stop() }

        controller.onOutputLine = { line in
            logs.append(line)
        }
        controller.onSupervisionStateChange = { state in
            states.append(state)
            if case .gaveUp(let attempts, _) = state, attempts == 2 {
                gaveUpExpectation.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start()) { error in
            XCTAssertTrue(error.localizedDescription.contains("instance lock held by pid 31679"))
        }

        wait(for: [gaveUpExpectation], timeout: 5.0)

        XCTAssertEqual(launchCount.value, 3, "expected initial launch plus 2 retry attempts")
        let recordedStates = states.all
        XCTAssertTrue(recordedStates.contains {
            if case .restarting(attempt: 1, _) = $0 { return true }
            return false
        }, "expected attempt 1 restarting state in \(recordedStates)")
        XCTAssertTrue(recordedStates.contains {
            if case .restarting(attempt: 2, _) = $0 { return true }
            return false
        }, "expected attempt 2 restarting state in \(recordedStates)")
        XCTAssertTrue(recordedStates.contains {
            if case .gaveUp(attempts: 2, let lastError) = $0 {
                return lastError?.contains("instance lock held by pid 31679") == true
            }
            return false
        }, "expected gaveUp state with lock error in \(recordedStates)")

        let recordedLogs = logs.lines
        XCTAssertTrue(recordedLogs.contains { $0.contains("restart attempt 1/2") }, "\(recordedLogs)")
        XCTAssertTrue(recordedLogs.contains { $0.contains("restart attempt 2/2") }, "\(recordedLogs)")
        XCTAssertTrue(recordedLogs.contains { $0.contains("restart launch failed:") }, "\(recordedLogs)")
        XCTAssertTrue(recordedLogs.contains { $0.contains("gave up after 2 restart attempts") }, "\(recordedLogs)")
    }

    func testLockHeldByInitiallyUnreachableEngineRecoversWhenSocketComesUp() throws {
        let fixture = try Fixture()
        let launchCount = Counter()
        let recovered = expectation(description: "recovered to running once socket became reachable")

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                let count = launchCount.increment()
                if count >= 2 {
                    fixture.socketControl.setReachable(true)
                }
                throw NSError(
                    domain: "Boss.EngineProcessController",
                    code: 1,
                    userInfo: [
                        NSLocalizedDescriptionKey:
                            "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
                    ]
                )
            }
        )
        defer { controller.stop() }

        controller.onSupervisionStateChange = { state in
            if state == .running {
                recovered.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start())
        wait(for: [recovered], timeout: 5.0)
        XCTAssertGreaterThanOrEqual(launchCount.value, 2)
    }

    func testKillSwitchOffDisablesLockAdoptionAndLaunchRetry() throws {
        let fixture = try Fixture()
        fixture.defaults.set(false, forKey: EngineProcessController.lockRecoveryEnabledKey)
        let launchCount = Counter()
        let states = StateRecorder()

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                launchCount.increment()
                fixture.socketControl.setReachable(true)
                throw NSError(
                    domain: "Boss.EngineProcessController",
                    code: 1,
                    userInfo: [
                        NSLocalizedDescriptionKey:
                            "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
                    ]
                )
            }
        )
        defer { controller.stop() }

        let surfaced = expectation(description: "initial failure surfaced")
        controller.onSupervisionStateChange = { state in
            states.append(state)
            if case .restartFailed = state {
                surfaced.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start())
        wait(for: [surfaced], timeout: 1.0)
        Thread.sleep(forTimeInterval: 0.35)

        XCTAssertEqual(launchCount.value, 1, "kill switch OFF must not retry")
        XCTAssertFalse(states.all.contains {
            if case .restarting = $0 { return true }
            return false
        })
    }

    @MainActor
    func testProductListLoadingViewRendersActionableFailureStates() {
        let lockError = "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
        for state in [
            EngineSupervisionState.restartFailed(attempt: nil, message: lockError),
            EngineSupervisionState.restarting(attempt: 2, retryAfter: 4),
            EngineSupervisionState.gaveUp(attempts: 6, lastError: lockError),
        ] {
            let host = NSHostingView(
                rootView: ProductListLoadingView(
                    isConnected: false,
                    since: nil,
                    supervisionState: state,
                    isRestarting: false,
                    onRestart: {}
                )
            )
            XCTAssertGreaterThan(host.fittingSize.width, 0)
            XCTAssertGreaterThan(host.fittingSize.height, 0)
        }
    }
}

private extension EngineLockRecoveryTests {
    final class Counter: @unchecked Sendable {
        private let lock = NSLock()
        private var count = 0

        var value: Int {
            lock.withLock { count }
        }

        @discardableResult
        func increment() -> Int {
            lock.withLock {
                count += 1
                return count
            }
        }
    }

    final class LogRecorder: @unchecked Sendable {
        private let lock = NSLock()
        private var entries: [String] = []

        var lines: [String] {
            lock.withLock { entries }
        }

        func append(_ line: String) {
            lock.withLock { entries.append(line) }
        }
    }

    final class StateRecorder: @unchecked Sendable {
        private let lock = NSLock()
        private var states: [EngineSupervisionState] = []

        var all: [EngineSupervisionState] {
            lock.withLock { states }
        }

        func append(_ state: EngineSupervisionState) {
            lock.withLock { states.append(state) }
        }
    }

    final class FakeSocketControl: EngineSocketControlling, @unchecked Sendable {
        private let lock = NSLock()
        private let socketPath: String
        private let expectedFingerprint: String?
        private let runningPid: pid_t?
        private var reachable = false
        private var requests: [String] = []
        private var shutdowns: [String] = []

        init(socketPath: String, expectedFingerprint: String?, runningPid: pid_t?) {
            self.socketPath = socketPath
            self.expectedFingerprint = expectedFingerprint
            self.runningPid = runningPid
        }

        func setReachable(_ value: Bool) {
            lock.withLock { reachable = value }
        }

        var fingerprintRequests: [String] {
            lock.withLock { requests }
        }

        var shutdownRequests: [String] {
            lock.withLock { shutdowns }
        }

        func isReachable(socketPath: String, timeoutSeconds _: Double) -> Bool {
            lock.withLock { reachable && socketPath == self.socketPath }
        }

        func peerPID(socketPath: String, timeoutSeconds _: Double) -> pid_t? {
            lock.withLock { (reachable && socketPath == self.socketPath) ? runningPid : nil }
        }

        func fingerprint(socketPath: String, timeoutSeconds _: Double) -> String? {
            lock.withLock { requests.append(socketPath) }
            return expectedFingerprint
        }

        func shutdown(socketPath: String, tokenPath _: String, timeoutSeconds _: Double) throws -> pid_t? {
            lock.withLock { shutdowns.append(socketPath) }
            return runningPid
        }

        func waitForClose(socketPath _: String, timeoutSeconds _: Double) -> Bool {
            true
        }
    }

    struct FakeProcessObserver: EngineProcessObserving {
        func isRunning(_: pid_t) -> Bool { false }
        func isLikelyEngine(_: pid_t) -> Bool { true }
        func sendSignal(_: pid_t, _: Int32) {}
    }

    struct Fixture {
        static let fastRestartPolicy = EngineRestartPolicy(
            backoffSchedule: [0.05, 0.05],
            maximumAttempts: 2,
            pollInterval: 0.05,
            healthyResetInterval: 60,
            consecutiveFailureThreshold: 1
        )

        let temp: URL
        let paths: BossEnginePaths
        let bundledEnginePath: String
        let socketControl: FakeSocketControl
        let defaults: UserDefaults

        init() throws {
            let testRoot = ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                .map { URL(fileURLWithPath: $0, isDirectory: true) }
                ?? FileManager.default.temporaryDirectory
            temp = testRoot.appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)

            let primarySocket = temp.appendingPathComponent("engine.sock").path
            paths = BossEnginePaths(
                socketPath: primarySocket,
                pidPath: temp.appendingPathComponent("engine.pid").path,
                controlTokenPath: temp.appendingPathComponent("engine-control.token").path,
                legacySocketPath: nil,
                legacyPIDPath: nil
            )
            bundledEnginePath = temp.appendingPathComponent("bundled-engine").path
            let contents = Data("bundled engine fixture".utf8)
            try contents.write(to: URL(fileURLWithPath: bundledEnginePath))
            let fingerprint = SHA256.hash(data: contents).prefix(6)
                .map { String(format: "%02x", $0) }
                .joined()
            socketControl = FakeSocketControl(
                socketPath: primarySocket,
                expectedFingerprint: fingerprint,
                runningPid: 31679
            )
            defaults = UserDefaults(suiteName: "EngineLockRecoveryTests.\(UUID().uuidString)")!
        }

        func makeController(
            restartPolicy: EngineRestartPolicy = .default,
            launchHandler: @escaping @Sendable (String, String?, String) throws -> pid_t
        ) -> EngineProcessController {
            EngineProcessController(
                paths: paths,
                launchDirectory: temp.path,
                forceRestart: false,
                stopOnExit: false,
                restartPolicy: restartPolicy,
                socketControl: socketControl,
                processObserver: FakeProcessObserver(),
                bundledEnginePathOverride: bundledEnginePath,
                launchHandler: launchHandler,
                defaults: defaults
            )
        }
    }
}
