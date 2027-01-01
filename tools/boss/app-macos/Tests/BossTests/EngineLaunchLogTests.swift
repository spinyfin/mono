import XCTest
@testable import Boss

final class EngineLaunchLogTests: XCTestCase {
    func testPreservesPreviousStderrAcrossRepeatedLaunches() throws {
        let directory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let current = directory.appendingPathComponent("engine-launch.log")
        let previous = current.appendingPathExtension("previous")

        try EngineLaunchLog.preservePrevious(at: current)
        XCTAssertFalse(FileManager.default.fileExists(atPath: previous.path))
        try Data("first panic".utf8).write(to: current)
        try EngineLaunchLog.preservePrevious(at: current)
        try Data("next launch failure".utf8).write(to: current)
        XCTAssertEqual(try String(contentsOf: previous, encoding: .utf8), "first panic")

        try EngineLaunchLog.preservePrevious(at: current)
        XCTAssertEqual(try String(contentsOf: previous, encoding: .utf8), "next launch failure")
        XCTAssertFalse(FileManager.default.fileExists(atPath: current.path))
    }

    func testRotationFailureIsReportedAndDoesNotThrow() throws {
        let directory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let current = directory.appendingPathComponent("engine-launch.log")
        try Data("panic".utf8).write(to: current)
        // A read-only directory makes the move fail.
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: directory.path)
        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: directory.path)
            try? FileManager.default.removeItem(at: directory)
        }
        try XCTSkipIf(geteuid() == 0, "root ignores directory permissions")

        var reports: [String] = []
        EngineLaunchLog.preservePreviousOrReport(at: current) { reports.append($0) }
        XCTAssertEqual(reports.count, 1)
        XCTAssertTrue(reports[0].contains("launching anyway"))
    }

    /// Controller-level: a rotation failure must not stop the engine launching.
    func testLaunchProceedsWhenLogRotationFails() async throws {
        let directory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        // A stale `.previous` that cannot be removed (non-empty, with a
        // read-only subdirectory) makes the rotation fail without affecting
        // the rest of the state directory.
        let current = directory.appendingPathComponent("engine-launch.log")
        try Data("old panic".utf8).write(to: current)
        let stuck = current.appendingPathExtension("previous").appendingPathComponent("sub")
        try FileManager.default.createDirectory(at: stuck, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: stuck.appendingPathComponent("file"))
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: stuck.path)
        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: stuck.path)
            try? FileManager.default.removeItem(at: directory)
        }
        try XCTSkipIf(geteuid() == 0, "root ignores directory permissions")

        let paths = BossEnginePaths(
            socketPath: directory.appendingPathComponent("engine.sock").path,
            pidPath: directory.appendingPathComponent("engine.pid").path,
            controlTokenPath: directory.appendingPathComponent("engine-control.token").path,
            legacySocketPath: directory.appendingPathComponent("legacy.sock").path,
            legacyPIDPath: directory.appendingPathComponent("legacy.pid").path
        )
        let controller = EngineProcessController(
            paths: paths,
            launchDirectory: directory.path,
            forceRestart: false,
            stopOnExit: false,
            restartPolicy: .default,
            socketControl: NeverReachableSocketControl(),
            processObserver: RealEngineProcessObserver(),
            // The hermetic test sandbox cannot exec the real detached shell, so
            // the seam stands in for it; log rotation runs ahead of the seam.
            launchHandler: { _, _, _ in 4242 }
        )
        let lines = LineCollector()
        let rotationReported = expectation(description: "log rotation failure delivered")
        let launchReported = expectation(description: "detached engine launch delivered")
        controller.onOutputLine = { line in
            lines.append(line)
            if line.contains("could not preserve previous") && line.contains("launching anyway") {
                rotationReported.fulfill()
            }
            if line.contains("[engine launch] detached pid=4242") {
                launchReported.fulfill()
            }
        }

        try controller.start()
        controller.stop()
        // Output is delivered by main-actor tasks. Elapsed time does not
        // establish that either callback has run, especially in a full shard.
        await fulfillment(of: [rotationReported, launchReported], timeout: 2)

        let all = lines.all
        XCTAssertTrue(all.contains { $0.contains("could not preserve previous") && $0.contains("launching anyway") }, "\(all)")
        XCTAssertTrue(all.contains { $0.contains("[engine launch] detached pid=4242") }, "\(all)")
    }
}

private struct NeverReachableSocketControl: EngineSocketControlling {
    func isReachable(socketPath _: String, timeoutSeconds _: Double) -> Bool { false }
    func peerPID(socketPath _: String, timeoutSeconds _: Double) -> pid_t? { nil }
    func fingerprint(socketPath _: String, timeoutSeconds _: Double) -> String? { nil }
    func shutdown(socketPath _: String, tokenPath _: String, timeoutSeconds _: Double) throws -> pid_t? { nil }
    func waitForClose(socketPath _: String, timeoutSeconds _: Double) -> Bool { true }
}

private final class LineCollector: @unchecked Sendable {
    private let lock = NSLock()
    private var lines: [String] = []
    func append(_ line: String) { lock.withLock { lines.append(line) } }
    var all: [String] { lock.withLock { lines } }
}
