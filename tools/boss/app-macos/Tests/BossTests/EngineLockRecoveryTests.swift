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
        let readyCount = Counter()
        let logs = LogRecorder()
        let states = StateRecorder()
        let adoptionLogged = expectation(description: "adopted healthy compatible lock holder logged")
        let engineReady = expectation(description: "onEngineReady fired after adoption")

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
        controller.onEngineReady = {
            if readyCount.increment() == 1 {
                engineReady.fulfill()
            }
        }

        try controller.start()
        wait(for: [adoptionLogged, engineReady], timeout: 2.0)

        XCTAssertEqual(launchCount.value, 1)
        XCTAssertEqual(readyCount.value, 1)
        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
        XCTAssertTrue(states.all.allSatisfy { $0 == .running }, "unexpected failure states: \(states.all)")
        XCTAssertTrue(
            logs.lines.contains { $0.contains("[engine version-check ok]") },
            "expected version-check ok log in \(logs.lines)"
        )
    }

    @MainActor
    func testAppStartupWithHealthyCompatibleLockHolderReachesConnected() throws {
        let fixture = try Fixture()
        let serverBox = ServerBox(try TestSocketServer(path: fixture.paths.socketPath))
        let accepted = expectation(description: "fake engine socket accepted EngineClient connection")
        let peerBox = PeerBox()

        DispatchQueue.global(qos: .userInitiated).async {
            if let peer = serverBox.accept(timeout: 5.0) {
                peerBox.set(peer)
                accepted.fulfill()
            }
        }
        defer { peerBox.close() }

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                // Lock holder is already serving the Unix socket with a matching
                // version fingerprint.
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

        let model = ChatViewModel(
            paths: fixture.paths,
            defaults: fixture.defaults,
            processController: controller,
            allowStartupInTestContext: true
        )
        defer {
            controller.stop()
            model.engine.stop()
        }

        model.startIfNeeded()
        wait(for: [accepted], timeout: 5.0)

        let connected = waitUntil(timeout: 3.0) { model.isConnected }
        XCTAssertTrue(connected, "expected ChatViewModel to reach isConnected == true after adopting lock holder")
        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
    }

    func testSlowToBindLiveLockHolderIsWaitedOutAndAdoptedWithoutSignals() throws {
        let fixture = try Fixture()
        // Simulate a live lock holder that already wrote its pid file before
        // opening the DB and binding its socket.
        let holderPID: pid_t = 31679
        try "\(holderPID)\n".write(toFile: fixture.paths.pidPath, atomically: true, encoding: .utf8)
        fixture.processObserver.setRunning(holderPID, true)

        let launchCount = Counter()
        let ready = expectation(description: "adopted late-binding lock holder")

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            lockHolderStartupTimeout: 2.0,
            launchHandler: { _, _, _ in
                launchCount.increment()
                throw NSError(
                    domain: "Boss.EngineProcessController",
                    code: 1,
                    userInfo: [
                        NSLocalizedDescriptionKey:
                            "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid \(holderPID)"
                    ]
                )
            }
        )
        defer { controller.stop() }

        controller.onEngineReady = {
            ready.fulfill()
        }

        // Bind the socket 150ms after start begins — well inside the startup window.
        DispatchQueue.global(qos: .userInitiated).asyncAfter(deadline: .now() + 0.15) {
            fixture.socketControl.setReachable(true)
        }

        try controller.start()
        wait(for: [ready], timeout: 3.0)

        XCTAssertEqual(launchCount.value, 0, "should wait for and adopt live pid-file holder before launching")
        XCTAssertTrue(fixture.processObserver.sentSignals.isEmpty, "must not SIGTERM/SIGKILL a starting lock holder: \(fixture.processObserver.sentSignals)")
        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
    }

    func testIncompatibleLockHolderIsReplacedAndNeverAdopted() throws {
        let fixture = try Fixture(runningFingerprint: "000000000000")
        let launchCount = Counter()
        let readyCount = Counter()
        let logs = LogRecorder()
        let ready = expectation(description: "replacement engine ready")

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            launchHandler: { _, _, _ in
                let attempt = launchCount.increment()
                if attempt == 1 {
                    // First launch hits an incompatible lock holder already
                    // serving the socket.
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
                // Second launch succeeds with the bundled engine.
                fixture.socketControl.setFingerprint(fixture.bundledFingerprint)
                fixture.socketControl.setReachable(true)
                return 42001
            }
        )
        defer { controller.stop() }

        controller.onOutputLine = { line in logs.append(line) }
        controller.onEngineReady = {
            if readyCount.increment() == 1 {
                ready.fulfill()
            }
        }

        try controller.start()
        wait(for: [ready], timeout: 2.0)

        XCTAssertEqual(launchCount.value, 2, "expected initial lock-held failure then replacement launch")
        XCTAssertEqual(readyCount.value, 1, "onEngineReady must fire only after replacement succeeds")
        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertEqual(fixture.socketControl.shutdownRequests, [fixture.paths.socketPath])
        XCTAssertTrue(
            logs.lines.contains { $0.contains("replaced incompatible lock holder") },
            "expected replacement log in \(logs.lines)"
        )
    }

    func testProbeDrivenRecoveryVerifiesVersionBeforeConnecting() throws {
        let fixture = try Fixture(runningFingerprint: "000000000000")
        let launchCount = Counter()
        let clientConnected = BoolBox(false)
        let ready = expectation(description: "onEngineReady fired after incompatible holder replaced")
        let returnedToRunning = expectation(description: "supervision returned to running via livenessProbe")
        let returnedFulfilled = BoolBox(false)

        let controller = fixture.makeController(
            restartPolicy: Fixture.fastRestartPolicy,
            livenessProbe: { clientConnected.value },
            lockHolderStartupTimeout: 0.05,
            launchHandler: { _, _, _ in
                let attempt = launchCount.increment()
                if attempt == 1 {
                    // Initial launch fails while holder has not yet bound.
                    throw NSError(
                        domain: "Boss.EngineProcessController",
                        code: 1,
                        userInfo: [
                            NSLocalizedDescriptionKey:
                                "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
                        ]
                    )
                }
                // After supervision detects the incompatible holder and shuts it
                // down, the replacement launch succeeds.
                fixture.socketControl.setFingerprint(fixture.bundledFingerprint)
                fixture.socketControl.setReachable(true)
                return 42002
            }
        )
        defer { controller.stop() }

        controller.onEngineReady = {
            // Only connect the client when the controller confirms a verified
            // engine is ready — never blindly on initial launch failure.
            clientConnected.set(true)
            ready.fulfill()
        }
        controller.onSupervisionStateChange = { state in
            if state == .running, clientConnected.value, !returnedFulfilled.value {
                returnedFulfilled.set(true)
                returnedToRunning.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start())
        XCTAssertFalse(clientConnected.value, "client must not connect before version check")

        // Now the incompatible lock holder finishes binding its socket.
        fixture.socketControl.setReachable(true)

        wait(for: [ready, returnedToRunning], timeout: 5.0)
        XCTAssertEqual(fixture.socketControl.shutdownRequests, [fixture.paths.socketPath])
        XCTAssertGreaterThanOrEqual(launchCount.value, 2)
    }

    func testManualRestartFailureReenablesSupervisionAndHonorsKillSwitch() throws {
        // Case 1: kill switch ON -> failed manual restart re-enables supervision
        // with willRetry == true and recovers on retry.
        do {
            let fixture = try Fixture()
            let launchCount = Counter()
            let states = StateRecorder()
            let recovered = expectation(description: "recovered after failed manual restart")

            let controller = fixture.makeController(
                restartPolicy: Fixture.fastRestartPolicy,
                lockHolderStartupTimeout: 0.05,
                launchHandler: { _, _, _ in
                    let attempt = launchCount.increment()
                    if attempt == 1 {
                        throw NSError(
                            domain: "Boss.EngineProcessController",
                            code: 1,
                            userInfo: [
                                NSLocalizedDescriptionKey:
                                    "engine process pid=31661 exited before its socket became reachable: Error: instance lock held by pid 31679"
                            ]
                        )
                    }
                    fixture.socketControl.setReachable(true)
                    return 42003
                }
            )
            defer { controller.stop() }

            controller.onSupervisionStateChange = { state in
                states.append(state)
                if state == .running {
                    recovered.fulfill()
                }
            }

            XCTAssertThrowsError(try controller.restart())
            wait(for: [recovered], timeout: 5.0)

            XCTAssertGreaterThanOrEqual(launchCount.value, 2)
            XCTAssertTrue(
                states.all.contains {
                    if case .restartFailed(_, _, let willRetry) = $0 { return willRetry }
                    return false
                },
                "expected .restartFailed(..., willRetry: true) in \(states.all)"
            )
        }

        // Case 2: kill switch OFF -> failed manual restart does NOT schedule
        // retries and reports willRetry == false.
        do {
            let fixture = try Fixture()
            fixture.defaults.set(false, forKey: EngineProcessController.lockRecoveryEnabledKey)
            let launchCount = Counter()
            let states = StateRecorder()
            let surfaced = expectation(description: "restart failure surfaced with willRetry == false")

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

            controller.onSupervisionStateChange = { state in
                states.append(state)
                if case .restartFailed(_, _, let willRetry) = state, !willRetry {
                    surfaced.fulfill()
                }
            }

            XCTAssertThrowsError(try controller.restart())
            wait(for: [surfaced], timeout: 1.0)
            Thread.sleep(forTimeInterval: 0.25)

            XCTAssertEqual(launchCount.value, 1, "kill switch OFF must not retry after manual restart failure")
            XCTAssertFalse(states.all.contains {
                if case .restarting = $0 { return true }
                return false
            })
        }
    }

    func testTurningKillSwitchOffStopsActiveLockRecoveryRetryLoop() throws {
        let fixture = try Fixture()
        let launchCount = Counter()
        let states = StateRecorder()
        let firstRetryScheduled = expectation(description: "first retry scheduled")
        let stoppedWithoutRetry = expectation(description: "retry loop stopped with willRetry == false")
        let firstRetryFulfilled = BoolBox(false)
        let stoppedFulfilled = BoolBox(false)

        let policy = EngineRestartPolicy(
            backoffSchedule: [0.25, 0.25, 0.25, 0.25],
            maximumAttempts: 4,
            pollInterval: 0.05,
            healthyResetInterval: 60,
            consecutiveFailureThreshold: 1
        )
        let controller = fixture.makeController(
            restartPolicy: policy,
            lockHolderStartupTimeout: 0.01,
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

        controller.onSupervisionStateChange = { state in
            states.append(state)
            if case .restarting(attempt: 1, _) = state, !firstRetryFulfilled.value {
                firstRetryFulfilled.set(true)
                // Flip the runtime kill switch OFF while retry 1 is pending.
                fixture.defaults.set(false, forKey: EngineProcessController.lockRecoveryEnabledKey)
                firstRetryScheduled.fulfill()
            }
            if case .restartFailed(_, _, let willRetry) = state, !willRetry, !stoppedFulfilled.value {
                stoppedFulfilled.set(true)
                stoppedWithoutRetry.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start())
        wait(for: [firstRetryScheduled, stoppedWithoutRetry], timeout: 3.0)
        Thread.sleep(forTimeInterval: 0.35)

        XCTAssertEqual(launchCount.value, 1, "turning kill switch OFF must cancel pending retry attempts")
        XCTAssertFalse(states.all.contains {
            if case .gaveUp = $0 { return true }
            return false
        })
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

        let surfaced = expectation(description: "initial failure surfaced with willRetry == false")
        controller.onSupervisionStateChange = { state in
            states.append(state)
            if case .restartFailed(_, _, let willRetry) = state, !willRetry {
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
            EngineSupervisionState.restartFailed(attempt: nil, message: lockError, willRetry: true),
            EngineSupervisionState.restartFailed(attempt: nil, message: lockError, willRetry: false),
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
    @MainActor
    func waitUntil(timeout: TimeInterval, predicate: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if predicate() { return true }
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        return predicate()
    }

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

    final class BoolBox: @unchecked Sendable {
        private let lock = NSLock()
        private var flag: Bool

        init(_ initial: Bool) { self.flag = initial }

        var value: Bool { lock.withLock { flag } }

        func set(_ newValue: Bool) { lock.withLock { flag = newValue } }
    }

    final class ServerBox: @unchecked Sendable {
        private let server: TestSocketServer

        init(_ server: TestSocketServer) {
            self.server = server
        }

        func accept(timeout: TimeInterval) -> TestSocketServer.Peer? {
            server.accept(timeout: timeout)
        }
    }

    final class PeerBox: @unchecked Sendable {
        private let lock = NSLock()
        private var peer: TestSocketServer.Peer?

        func set(_ peer: TestSocketServer.Peer) {
            lock.withLock { self.peer = peer }
        }

        func close() {
            lock.withLock {
                peer?.close()
                peer = nil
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
        private var currentFingerprint: String?
        private let runningPid: pid_t?
        private var reachable = false
        private var requests: [String] = []
        private var shutdowns: [String] = []

        init(socketPath: String, expectedFingerprint: String?, runningPid: pid_t?) {
            self.socketPath = socketPath
            self.currentFingerprint = expectedFingerprint
            self.runningPid = runningPid
        }

        func setReachable(_ value: Bool) {
            lock.withLock { reachable = value }
        }

        func setFingerprint(_ value: String?) {
            lock.withLock { currentFingerprint = value }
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
            lock.withLock {
                requests.append(socketPath)
                return currentFingerprint
            }
        }

        func shutdown(socketPath: String, tokenPath _: String, timeoutSeconds _: Double) throws -> pid_t? {
            lock.withLock {
                shutdowns.append(socketPath)
                reachable = false
            }
            return runningPid
        }

        func waitForClose(socketPath _: String, timeoutSeconds _: Double) -> Bool {
            true
        }
    }

    final class FakeProcessObserver: EngineProcessObserving, @unchecked Sendable {
        private let lock = NSLock()
        private var runningPIDs: Set<pid_t> = []
        private var signals: [(pid: pid_t, signal: Int32)] = []

        func setRunning(_ pid: pid_t, _ running: Bool) {
            lock.withLock {
                if running {
                    runningPIDs.insert(pid)
                } else {
                    runningPIDs.remove(pid)
                }
            }
        }

        var sentSignals: [(pid: pid_t, signal: Int32)] {
            lock.withLock { signals }
        }

        func isRunning(_ pid: pid_t) -> Bool {
            lock.withLock { runningPIDs.contains(pid) }
        }

        func isLikelyEngine(_: pid_t) -> Bool { true }

        func sendSignal(_ pid: pid_t, _ signal: Int32) {
            lock.withLock { signals.append((pid: pid, signal: signal)) }
        }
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
        let bundledFingerprint: String
        let socketControl: FakeSocketControl
        let processObserver: FakeProcessObserver
        let defaults: UserDefaults

        init(runningFingerprint: String? = nil) throws {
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
            bundledFingerprint = fingerprint
            socketControl = FakeSocketControl(
                socketPath: primarySocket,
                expectedFingerprint: runningFingerprint ?? fingerprint,
                runningPid: 31679
            )
            processObserver = FakeProcessObserver()
            defaults = UserDefaults(suiteName: "EngineLockRecoveryTests.\(UUID().uuidString)")!
        }

        func makeController(
            restartPolicy: EngineRestartPolicy = .default,
            livenessProbe: (@Sendable () -> Bool)? = nil,
            lockHolderStartupTimeout: TimeInterval = 0.2,
            launchHandler: @escaping @Sendable (String, String?, String) throws -> pid_t
        ) -> EngineProcessController {
            EngineProcessController(
                paths: paths,
                launchDirectory: temp.path,
                forceRestart: false,
                stopOnExit: false,
                restartPolicy: restartPolicy,
                socketControl: socketControl,
                processObserver: processObserver,
                stopPolicy: EngineStopPolicy(
                    socketCloseTimeout: 0.2,
                    pidExitTimeout: 0.2,
                    termWaitTimeout: 0.2,
                    killWaitTimeout: 0.2,
                    pollInterval: 0.01
                ),
                bundledEnginePathOverride: bundledEnginePath,
                launchHandler: launchHandler,
                livenessProbe: livenessProbe,
                defaults: defaults,
                lockHolderStartupTimeout: lockHolderStartupTimeout
            )
        }
    }
}
