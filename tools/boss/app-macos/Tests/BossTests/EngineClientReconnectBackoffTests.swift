import Darwin
import XCTest
import os
@testable import Boss

/// Regression guard for the reconnect backoff added so a dropped
/// frontend socket (e.g. the engine tearing down a wedged/slow app
/// session, or a transient socket error) doesn't hammer the engine with
/// a fresh connect attempt every second forever. `EngineClient` now
/// escalates its reconnect delay across consecutive failed attempts
/// (`reconnectDelays`, with upward-only jitter) instead of a flat
/// 1-second retry, and only resets the delay once a registered session
/// has stayed up for `stableSessionInterval`.
///
/// The end-to-end tests spin up a real Unix-domain socket server (no
/// Rust engine needed) that accepts each connection and immediately
/// closes it — with or without first sending `app_session_registered` —
/// so every reconnect attempt counts as a fresh failure and the gaps
/// between accepts should escalate.
final class EngineClientReconnectBackoffTests: XCTestCase {
    func testReconnectDelayEscalatesAcrossConsecutiveFailures() throws {
        try assertReconnectGapsEscalate(greeting: nil, neededAccepts: 4)
    }

    /// A session that completes `RegisterAppSession` and is then dropped
    /// straight away (an undecodable frame, an evicted session) must keep
    /// backing off. The backoff used to reset the moment
    /// `app_session_registered` arrived, so this loop reconnected every
    /// 0.5 s forever, re-running the app's start-up reads each time.
    func testReconnectDelayEscalatesWhenSessionsRegisterThenDropImmediately() throws {
        // Three accepts (two gaps, ~1.5 s) are enough: the old reset made
        // both gaps ~0.5 s, which fails the escalation check.
        try assertReconnectGapsEscalate(
            greeting: Data("{\"payload\":{\"type\":\"app_session_registered\"}}\n".utf8),
            neededAccepts: 3
        )
    }

    func testJitteredDelayStaysWithinBoundsAndNeverOverlapsTheNextStep() {
        let steps = EngineClient.reconnectDelays
        let jitter = EngineClient.reconnectJitterFraction
        for (attempt, base) in steps.enumerated() {
            XCTAssertEqual(EngineClient.reconnectDelay(attempt: attempt, unitRandom: 0), base, accuracy: 1e-9)
            XCTAssertEqual(EngineClient.reconnectDelay(attempt: attempt, unitRandom: 1), base * (1 + jitter), accuracy: 1e-9)
            let mid = EngineClient.reconnectDelay(attempt: attempt, unitRandom: 0.5)
            XCTAssertGreaterThan(mid, base)
            XCTAssertLessThan(mid, base * (1 + jitter))
            if attempt + 1 < steps.count {
                // Strict escalation survives jitter: the longest draw for one
                // step is shorter than the shortest draw for the next.
                XCTAssertLessThan(
                    EngineClient.reconnectDelay(attempt: attempt, unitRandom: 1),
                    EngineClient.reconnectDelay(attempt: attempt + 1, unitRandom: 0)
                )
            }
        }
        // Bounded: past the schedule, and for out-of-range draws, the delay
        // is clamped to the last step plus its jitter.
        let ceiling = steps[steps.count - 1] * (1 + jitter)
        XCTAssertEqual(EngineClient.reconnectDelay(attempt: 1_000, unitRandom: 7), ceiling, accuracy: 1e-9)
        XCTAssertEqual(EngineClient.reconnectDelay(attempt: -3, unitRandom: -1), steps[0], accuracy: 1e-9)
        XCTAssertLessThanOrEqual(ceiling, 40)
    }

    func testOnlyAStableRegisteredSessionResetsTheBackoff() {
        let stable = EngineClient.stableSessionInterval
        XCTAssertEqual(EngineClient.attemptAfterDisconnect(current: 4, registeredFor: nil), 4, "never registered")
        XCTAssertEqual(EngineClient.attemptAfterDisconnect(current: 4, registeredFor: 0.01), 4, "dropped right after registering")
        XCTAssertEqual(EngineClient.attemptAfterDisconnect(current: 4, registeredFor: stable - 0.1), 4)
        XCTAssertEqual(EngineClient.attemptAfterDisconnect(current: 4, registeredFor: stable), 0)
        XCTAssertEqual(EngineClient.attemptAfterDisconnect(current: 4, registeredFor: 3_600), 0)
    }

    private func assertReconnectGapsEscalate(greeting: Data?, neededAccepts: Int) throws {
        let temporaryDirectory = ProcessInfo.processInfo.environment["TEST_TMPDIR"]
            ?? NSTemporaryDirectory()
        let socketPath = "\(temporaryDirectory)/boss-engineclient-backoff-test-\(UUID().uuidString).sock"
        defer { unlink(socketPath) }

        let server = try ImmediatelyClosingUnixSocketServer(path: socketPath)
        let acceptTimes = OSAllocatedUnfairLock(initialState: [Date]())
        let exp = expectation(description: "enough reconnect attempts observed")

        server.acceptRepeatedlyAndCloseImmediately(writing: greeting) {
            let count: Int = acceptTimes.withLock {
                $0.append(Date())
                return $0.count
            }
            if count == neededAccepts {
                exp.fulfill()
            }
        }

        let client = EngineClient(socketPath: socketPath)
        client.onEvent = { _ in }
        client.start()
        defer { client.stop() }

        // Delays are 0.5, 1, 2, 4... seconds plus up to 25% upward jitter;
        // four accepts span ~3.5-4.4s of scheduled backoff plus connection
        // overhead.
        wait(for: [exp], timeout: 10)

        let times = acceptTimes.withLock { $0 }
        XCTAssertEqual(times.count, neededAccepts)

        let gaps = zip(times, times.dropFirst()).map { $1.timeIntervalSince($0) }
        XCTAssertEqual(gaps.count, neededAccepts - 1)

        // The core property under test: backoff, not a flat retry — each
        // gap must be meaningfully larger than the previous one. A flat
        // 1-second retry (the pre-fix behavior) would make every gap
        // roughly equal and fail this.
        for i in 1..<gaps.count {
            XCTAssertGreaterThan(
                gaps[i], gaps[i - 1] * 1.3,
                "reconnect gap \(i) (\(gaps[i])s) did not escalate over gap \(i - 1) (\(gaps[i - 1])s) — backoff regression?"
            )
        }

        // Loose absolute bounds matching the 0.5/1/2 schedule (each step at
        // most 25% longer with jitter), generous enough to absorb scheduling
        // noise without caring about exact timing.
        XCTAssertGreaterThan(gaps[0], 0.3)
        XCTAssertLessThan(gaps[0], 1.2)
        if gaps.count > 2 {
            XCTAssertGreaterThan(gaps[2], 1.2)
        }
    }
}

/// Minimal Unix-domain socket listener for tests: accepts connections in
/// a loop and closes each one immediately after `invokingAcceptHandler`,
/// simulating an engine that never completes the `RegisterAppSession`
/// handshake. Mirrors `LineWritingUnixSocketServer` in
/// `EngineClientLargeMessageFramingTests.swift` but repeats instead of
/// accepting once.
private final class ImmediatelyClosingUnixSocketServer {
    private let listenFD: Int32

    init(path: String) throws {
        unlink(path)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NSError(domain: "ImmediatelyClosingUnixSocketServer", code: 1)
        }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let sunPathMax = MemoryLayout.size(ofValue: addr.sun_path)
        _ = path.withCString { cStr in
            withUnsafeMutablePointer(to: &addr.sun_path) { dst in
                memcpy(UnsafeMutableRawPointer(dst), cStr, min(strlen(cStr), sunPathMax - 1))
            }
        }
        let bindResult = withUnsafePointer(to: addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bindResult == 0 else {
            close(fd)
            throw NSError(domain: "ImmediatelyClosingUnixSocketServer", code: 2)
        }
        guard listen(fd, 8) == 0 else {
            close(fd)
            throw NSError(domain: "ImmediatelyClosingUnixSocketServer", code: 3)
        }
        listenFD = fd
    }

    /// Accepts connections forever (until the test process tears the
    /// listener down in `deinit`), writing `greeting` (if any) and then
    /// closing each one right away, invoking `onAccept` synchronously from
    /// the accept loop's background queue.
    func acceptRepeatedlyAndCloseImmediately(writing greeting: Data? = nil, onAccept: @escaping @Sendable () -> Void) {
        let fd = listenFD
        DispatchQueue.global(qos: .userInitiated).async {
            while true {
                let clientFD = accept(fd, nil, nil)
                guard clientFD >= 0 else { return }
                if let greeting {
                    greeting.withUnsafeBytes { bytes in
                        _ = Darwin.write(clientFD, bytes.baseAddress, bytes.count)
                    }
                }
                close(clientFD)
                onAccept()
            }
        }
    }

    deinit {
        close(listenFD)
    }
}
