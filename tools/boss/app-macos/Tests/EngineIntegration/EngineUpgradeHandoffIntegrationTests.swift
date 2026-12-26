import Darwin
import EngineFixtureReadiness
import Foundation
import XCTest
@testable import Boss

/// End-to-end verification that `EngineProcessController`'s upgrade handoff is
/// atomic with respect to `boss` CLI auto-start, driving real OS processes
/// (`engine_fixture_test` and `boss`).
final class EngineUpgradeHandoffIntegrationTests: XCTestCase {
    private var orderDiagnostics: EngineHandoffOrderDiagnostics?

    override func record(_ issue: XCTIssue) {
        if let orderDiagnostics {
            self.orderDiagnostics = nil
            print(orderDiagnostics.line())
        }
        super.record(issue)
    }

    func testCLIAutoStartDuringAppUpgradeGapWaitsForAppEngineAndSucceeds() throws {
        let env = ProcessInfo.processInfo.environment
        let runfiles = try XCTUnwrap(env["TEST_SRCDIR"])
        let root = try XCTUnwrap(env["TEST_TMPDIR"])
        let dir = URL(fileURLWithPath: root, isDirectory: true)
            .appendingPathComponent("handoff-on-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

        let engineBin = "\(runfiles)/_main/tools/boss/engine/core/engine_fixture_test"
        let bossBin = "\(runfiles)/_main/tools/boss/cli/boss"
        let socketPath = dir.appendingPathComponent("handoff.sock").path
        let pidPath = dir.appendingPathComponent("handoff.pid").path
        let tokenPath = dir.appendingPathComponent("handoff.control-token").path
        let auditPath = dir.appendingPathComponent("engine-audit.log").path

        // 1. Start the "old" engine (simulating a previous app version) and seed a product.
        let oldEngine = try spawnEngineProcess(
            engineBin: engineBin,
            socketPath: socketPath,
            auditPath: auditPath,
            stderrPath: dir.appendingPathComponent("old-engine.stderr").path,
            environment: baseCleanEnvironment(from: env, auditPath: auditPath, appPID: getpid())
        )
        defer { terminateIfRunning(oldEngine.process) }
        let oldPID = oldEngine.process.processIdentifier

        let productJSON = try runCLISync(
            bossBin: bossBin,
            engineBin: engineBin,
            socketPath: socketPath,
            auditPath: auditPath,
            arguments: ["--json", "product", "create", "--name", "Upgrade Handoff"]
        )
        let productID = try extractEntityID(from: productJSON, key: "product")

        // 2. Give `EngineProcessController` a distinct bundled fingerprint so `start()`
        //    takes the real `[engine upgrade]` Shutdown-RPC + replacement-launch path.
        let fakeBundledMarker = dir.appendingPathComponent("new-bundled-engine-bytes").path
        try Data("new-version-fingerprint-bytes".utf8).write(to: URL(fileURLWithPath: fakeBundledMarker))
        let paths = BossEnginePaths.forTest(
            socketPath: socketPath,
            pidPath: pidPath,
            controlTokenPath: tokenPath
        )

        let cliBox = Box<RunningCLI?>(nil)
        let replacementBox = Box<Process?>(nil)
        let controllerBox = Box<EngineProcessController?>(nil)
        defer {
            if let proc = replacementBox.get() {
                terminateIfRunning(proc)
            }
            if let cli = cliBox.get(), cli.process.isRunning {
                cli.process.terminate()
                cli.process.waitUntilExit()
            }
        }

        let controller = EngineProcessController(
            paths: paths,
            launchDirectory: dir.path,
            forceRestart: false,
            stopOnExit: true,
            bundledEnginePathOverride: fakeBundledMarker,
            launchHandler: { _, bossBinDir, launchSocket in
                // Inside the handoff gap: old engine has already exited and `<pid>.handoff` is locked.
                XCTAssertFalse(oldEngine.process.isRunning, "old engine must be gone before replacement launches")
                XCTAssertTrue(
                    FileManager.default.fileExists(atPath: paths.handoffMarkerPath),
                    "handoff marker must exist across the gap"
                )

                // Spawn `boss product list --json` with auto-start ON right inside the gap.
                let cli = try self.spawnCLIAsync(
                    bossBin: bossBin,
                    engineBin: engineBin,
                    socketPath: launchSocket,
                    auditPath: auditPath,
                    arguments: ["--json", "product", "list"]
                )
                cliBox.set(cli)
                // Hold the gap open for 350ms so an unguarded CLI would easily spawn and steal the lock.
                Thread.sleep(forTimeInterval: 0.35)

                let controllerRef = try XCTUnwrap(controllerBox.get())
                var launchEnv = controllerRef.engineLaunchEnvironment(
                    bossBinDir: bossBinDir,
                    baseEnvironment: self.baseCleanEnvironment(from: env, auditPath: auditPath, appPID: nil)
                )
                launchEnv["BOSS_ENGINE_AUDIT_PATH"] = auditPath
                let replacement = try self.spawnEngineProcess(
                    engineBin: engineBin,
                    socketPath: launchSocket,
                    auditPath: auditPath,
                    stderrPath: dir.appendingPathComponent("new-engine.stderr").path,
                    environment: launchEnv
                )
                replacementBox.set(replacement.process)
                return replacement.process.processIdentifier
            }
        )
        controllerBox.set(controller)
        defer {
            controller.stop()
            controllerBox.set(nil)
        }

        try controller.start()

        let replacement = try XCTUnwrap(replacementBox.get())
        let cli = try XCTUnwrap(cliBox.get())
        let cliResult = cli.wait()
        XCTAssertEqual(
            cliResult.status,
            0,
            "CLI call in upgrade gap must wait and succeed; stdout=\(cliResult.stdout) stderr=\(cliResult.stderr)"
        )
        XCTAssertTrue(
            cliResult.stdout.contains(productID),
            "CLI output must contain seeded product \(productID); got: \(cliResult.stdout)"
        )
        XCTAssertTrue(replacement.isRunning, "app's replacement engine must stay running")

        let pidText = try String(contentsOfFile: pidPath, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        XCTAssertEqual(
            Int32(pidText),
            replacement.processIdentifier,
            "pid file must name the app's replacement engine"
        )
        XCTAssertFalse(
            FileManager.default.fileExists(atPath: paths.handoffMarkerPath),
            "handoff marker must be unlinked after upgrade handoff completes"
        )

        let auditLines = try readAuditRecords(at: auditPath)
        XCTAssertFalse(
            auditLines.contains { ($0["event"] as? String) == "instance_lock_failed" },
            "gated handoff must never produce instance_lock_failed: \(auditLines)"
        )
        let starts = auditLines.filter { ($0["event"] as? String) == "start" }
        XCTAssertEqual(
            starts.compactMap { ($0["pid"] as? NSNumber)?.int32Value },
            [oldPID, replacement.processIdentifier],
            "only the old and replacement app engines may start: \(starts)"
        )
        XCTAssertEqual(
            starts.compactMap { $0["launched_by"] as? String },
            ["app", "app"],
            "no standalone CLI engine may spawn during gated handoff"
        )
    }

    func testRuntimeKillSwitchOffRestoresCompetingCLIAutoStart() throws {
        let env = ProcessInfo.processInfo.environment
        let runfiles = try XCTUnwrap(env["TEST_SRCDIR"])
        let root = try XCTUnwrap(env["TEST_TMPDIR"])
        let dir = URL(fileURLWithPath: root, isDirectory: true)
            .appendingPathComponent("handoff-off-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)

        let engineBin = "\(runfiles)/_main/tools/boss/engine/core/engine_fixture_test"
        let bossBin = "\(runfiles)/_main/tools/boss/cli/boss"
        let socketPath = dir.appendingPathComponent("killswitch.sock").path
        let pidPath = dir.appendingPathComponent("killswitch.pid").path
        let tokenPath = dir.appendingPathComponent("killswitch.control-token").path
        let auditPath = dir.appendingPathComponent("engine-audit.log").path

        let oldEngine = try spawnEngineProcess(
            engineBin: engineBin,
            socketPath: socketPath,
            auditPath: auditPath,
            stderrPath: dir.appendingPathComponent("old-engine.stderr").path,
            environment: baseCleanEnvironment(from: env, auditPath: auditPath, appPID: 29_999)
        )
        defer { terminateIfRunning(oldEngine.process) }

        let diagnostics = EngineHandoffOrderDiagnostics(auditPath: auditPath, pidPath: pidPath)
        orderDiagnostics = diagnostics

        let productJSON = try runCLISync(
            bossBin: bossBin,
            engineBin: engineBin,
            socketPath: socketPath,
            auditPath: auditPath,
            arguments: ["--json", "product", "create", "--name", "Kill Switch Product"]
        )
        let productID = try extractEntityID(from: productJSON, key: "product")

        // Flip `engine_upgrade_handoff_gate` OFF at runtime over the live engine socket.
        try sendSetFeatureFlagRPC(
            socketPath: socketPath,
            flagName: EngineHandoffGuard.featureFlagName,
            enabled: false
        )

        let fakeBundledMarker = dir.appendingPathComponent("new-bundled-engine-bytes").path
        try Data("new-version-fingerprint-bytes".utf8).write(to: URL(fileURLWithPath: fakeBundledMarker))
        let paths = BossEnginePaths.forTest(
            socketPath: socketPath,
            pidPath: pidPath,
            controlTokenPath: tokenPath
        )
        XCTAssertFalse(EngineHandoffGuard.isGateEnabled(featureFlagsPath: paths.featureFlagsPath))
        let heldEngineCommand = try makeHeldEngineCommand(engineBin: engineBin, directory: dir)

        defer {
            // Reap whatever standalone engine the CLI auto-started in the gap.
            if let pidText = try? String(contentsOfFile: pidPath, encoding: .utf8)
                .trimmingCharacters(in: .whitespacesAndNewlines),
               let cliPID = pid_t(pidText),
               cliPID > 1
            {
                _ = Darwin.kill(cliPID, SIGTERM)
                let deadline = Date().addingTimeInterval(5)
                while Date() < deadline, Darwin.kill(cliPID, 0) == 0 {
                    Thread.sleep(forTimeInterval: 0.05)
                }
            }
        }

        let controllerBox = Box<EngineProcessController?>(nil)
        let controller = EngineProcessController(
            paths: paths,
            launchDirectory: dir.path,
            forceRestart: false,
            stopOnExit: false,
            bundledEnginePathOverride: fakeBundledMarker,
            launchHandler: { _, bossBinDir, launchSocket in
                XCTAssertFalse(
                    FileManager.default.fileExists(atPath: paths.handoffMarkerPath),
                    "kill switch off must suppress publishing the handoff marker"
                )

                // Run `boss product list` in the gap: with the kill switch off, CLI auto-start spawns
                // a standalone engine that claims the instance lock before the app launches its own.
                let out = try self.runCLISync(
                    bossBin: bossBin,
                    engineBin: engineBin,
                    socketPath: launchSocket,
                    auditPath: auditPath,
                    arguments: ["--json", "product", "list"],
                    extraEnvironment: ["BOSS_ENGINE_CMD": "\(heldEngineCommand) --socket-path '\(launchSocket)'"]
                )
                diagnostics.cliExited()
                XCTAssertTrue(String(data: out, encoding: .utf8)?.contains(productID) == true)

                let controllerRef = try XCTUnwrap(controllerBox.get())
                var launchEnv = controllerRef.engineLaunchEnvironment(
                    bossBinDir: bossBinDir,
                    baseEnvironment: self.baseCleanEnvironment(from: env, auditPath: auditPath, appPID: nil)
                )
                launchEnv["BOSS_ENGINE_AUDIT_PATH"] = auditPath
                diagnostics.appEngineStarting()
                let result = Result {
                    try self.spawnEngineProcess(
                        engineBin: engineBin,
                        socketPath: launchSocket,
                        auditPath: auditPath,
                        stderrPath: dir.appendingPathComponent("app-engine.stderr").path,
                        environment: launchEnv
                    ).process.processIdentifier
                }
                diagnostics.appEngineStartFinished(result)
                return try result.get()
            }
        )
        controllerBox.set(controller)
        defer {
            controller.stop()
            controllerBox.set(nil)
        }

        XCTAssertThrowsError(try controller.start()) { error in
            let msg = error.localizedDescription
            XCTAssertTrue(
                msg.contains("instance lock held") || msg.contains("already listening on the events socket"),
                "expected singleton lock/socket contention when kill switch is off; got: \(msg)"
            )
        }

        let auditLines = try readAuditRecords(at: auditPath)
        XCTAssertTrue(
            auditLines.contains {
                ($0["event"] as? String) == "start" && ($0["launched_by"] as? String) == "standalone"
            },
            "disabling the kill switch must allow standalone CLI auto-start in the gap: \(auditLines)"
        )
        XCTAssertTrue(
            auditLines.contains {
                ($0["event"] as? String) == "instance_lock_failed"
                    || (($0["event"] as? String) == "shutdown"
                        && (($0["reason"] as? String) ?? "").contains("already listening on the events socket"))
            },
            "app engine must lose singleton ownership to standalone CLI engine when kill switch is off: \(auditLines)"
        )
    }

    // MARK: - Helpers

    private final class Box<Value>: @unchecked Sendable {
        private let lock = NSLock()
        private var value: Value

        init(_ value: Value) {
            self.value = value
        }

        func set(_ newValue: Value) {
            lock.withLock { value = newValue }
        }

        func get() -> Value {
            lock.withLock { value }
        }
    }

    private struct SpawnedEngine {
        let process: Process
    }

    private struct RunningCLI {
        let process: Process
        let stdout: Pipe
        let stderr: Pipe

        func wait() -> (status: Int32, stdout: String, stderr: String) {
            let outData = stdout.fileHandleForReading.readDataToEndOfFile()
            let errData = stderr.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            return (
                process.terminationStatus,
                String(data: outData, encoding: .utf8) ?? "",
                String(data: errData, encoding: .utf8) ?? ""
            )
        }
    }

    private func baseCleanEnvironment(
        from env: [String: String],
        auditPath: String,
        appPID: Int32?
    ) -> [String: String] {
        var clean = env
        for key in [
            "BOSS_EVENTS_SOCKET",
            "BOSS_DB_PATH",
            "BOSS_PID_PATH",
            "BOSS_ENGINE_PID_PATH",
            "BOSS_CONTROL_TOKEN_PATH",
            "BOSS_ENGINE_CONTROL_TOKEN_PATH",
            "BOSS_RUN_ID",
            "BOSS_APP_PID",
            EngineHandoffGuard.tokenEnvironmentKey,
        ] {
            clean.removeValue(forKey: key)
        }
        clean["BOSS_ENGINE_AUDIT_PATH"] = auditPath
        if let appPID {
            clean["BOSS_APP_PID"] = String(appPID)
        }
        return clean
    }

    private func spawnEngineProcess(
        engineBin: String,
        socketPath: String,
        auditPath _: String,
        stderrPath: String,
        environment: [String: String]
    ) throws -> SpawnedEngine {
        FileManager.default.createFile(atPath: stderrPath, contents: nil)
        let stderrHandle = try FileHandle(forWritingTo: URL(fileURLWithPath: stderrPath))
        defer { try? stderrHandle.close() }

        let proc = Process()
        let stdout = Pipe()
        defer { try? stdout.fileHandleForReading.close() }
        proc.executableURL = URL(fileURLWithPath: engineBin)
        proc.arguments = ["--socket-path", socketPath]
        proc.environment = environment
        proc.standardOutput = stdout
        proc.standardError = stderrHandle
        try proc.run()
        try stdout.fileHandleForWriting.close()

        do {
            try EngineFixtureReadiness.waitForListening(socket: socketPath, output: stdout.fileHandleForReading)
        } catch {
            if proc.isRunning { proc.terminate() }
            proc.waitUntilExit()
            let stderrText = (try? String(contentsOfFile: stderrPath, encoding: .utf8)) ?? ""
            throw NSError(
                domain: "EngineUpgradeHandoffIntegrationTests",
                code: Int(proc.terminationStatus),
                userInfo: [NSLocalizedDescriptionKey: "\(error.localizedDescription): \(stderrText)"]
            )
        }
        return SpawnedEngine(process: proc)
    }

    private func spawnCLIAsync(
        bossBin: String,
        engineBin: String,
        socketPath: String,
        auditPath: String,
        arguments: [String],
        extraEnvironment: [String: String] = [:]
    ) throws -> RunningCLI {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: bossBin)
        proc.arguments = arguments
        var env = baseCleanEnvironment(from: ProcessInfo.processInfo.environment, auditPath: auditPath, appPID: nil)
        env["BOSS_SOCKET_PATH"] = socketPath
        env["BOSS_ENGINE_BIN"] = engineBin
        env.merge(extraEnvironment) { _, extra in extra }
        proc.environment = env
        let stdout = Pipe()
        let stderr = Pipe()
        proc.standardOutput = stdout
        proc.standardError = stderr
        try proc.run()
        try stdout.fileHandleForWriting.close()
        try stderr.fileHandleForWriting.close()
        return RunningCLI(process: proc, stdout: stdout, stderr: stderr)
    }

    /// A `BOSS_ENGINE_CMD` prefix that keeps a CLI-auto-started fixture engine
    /// alive after the CLI exits. A fixture engine shuts down within a second of
    /// its parent exiting, so the parent here is a shell that lasts as long as
    /// both the engine and this test process.
    private func makeHeldEngineCommand(engineBin: String, directory: URL) throws -> String {
        let script = directory.appendingPathComponent("hold-engine.sh")
        try Data(
            """
            '\(engineBin)' "$@" &
            engine=$!
            while kill -0 "$engine" 2>/dev/null && kill -0 \(getpid()) 2>/dev/null; do
                sleep 0.1
            done

            """.utf8
        ).write(to: script)
        return "/bin/sh '\(script.path)'"
    }

    private func runCLISync(
        bossBin: String,
        engineBin: String,
        socketPath: String,
        auditPath: String,
        arguments: [String],
        extraEnvironment: [String: String] = [:]
    ) throws -> Data {
        let running = try spawnCLIAsync(
            bossBin: bossBin,
            engineBin: engineBin,
            socketPath: socketPath,
            auditPath: auditPath,
            arguments: arguments,
            extraEnvironment: extraEnvironment
        )
        let result = running.wait()
        guard result.status == 0 else {
            throw NSError(
                domain: "EngineUpgradeHandoffIntegrationTests.CLI",
                code: Int(result.status),
                userInfo: [
                    NSLocalizedDescriptionKey: "boss \(arguments.joined(separator: " ")) exited \(result.status): \(result.stderr)",
                ]
            )
        }
        return Data(result.stdout.utf8)
    }

    private func extractEntityID(from jsonData: Data, key: String) throws -> String {
        let obj = try XCTUnwrap(try JSONSerialization.jsonObject(with: jsonData) as? [String: Any])
        if let direct = obj["id"] as? String {
            return direct
        }
        if let nested = obj[key] as? [String: Any], let id = nested["id"] as? String {
            return id
        }
        if let item = obj["item"] as? [String: Any], let id = item["id"] as? String {
            return id
        }
        throw NSError(
            domain: "EngineUpgradeHandoffIntegrationTests",
            code: 1,
            userInfo: [NSLocalizedDescriptionKey: "could not find id in \(obj)"]
        )
    }

    private func sendSetFeatureFlagRPC(socketPath: String, flagName: String, enabled: Bool) throws {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NSError(domain: "EngineUpgradeHandoffIntegrationTests", code: Int(errno))
        }
        defer { _ = Darwin.close(fd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = socketPath.utf8CString
        guard pathBytes.count <= MemoryLayout.size(ofValue: addr.sun_path) else {
            throw NSError(domain: "EngineUpgradeHandoffIntegrationTests", code: Int(ENAMETOOLONG))
        }
        pathBytes.withUnsafeBufferPointer { src in
            withUnsafeMutablePointer(to: &addr.sun_path) { dst in
                _ = memcpy(UnsafeMutableRawPointer(dst), src.baseAddress!, src.count)
            }
        }
        let connected = withUnsafePointer(to: addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connected == 0 else {
            throw NSError(domain: "EngineUpgradeHandoffIntegrationTests", code: Int(errno))
        }

        let requestID = "set-flag-test"
        let envelope: [String: Any] = [
            "request_id": requestID,
            "payload": [
                "type": "set_feature_flag",
                "name": flagName,
                "enabled": enabled,
            ],
        ]
        var payload = try JSONSerialization.data(withJSONObject: envelope)
        payload.append(0x0A)
        try payload.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var sent = 0
            while sent < raw.count {
                let n = Darwin.send(fd, base.advanced(by: sent), raw.count - sent, 0)
                guard n > 0 else {
                    throw NSError(domain: "EngineUpgradeHandoffIntegrationTests", code: Int(errno))
                }
                sent += n
            }
        }

        var response = Data()
        var buf = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.recv(fd, &buf, buf.count, 0)
            guard n > 0 else {
                throw NSError(domain: "EngineUpgradeHandoffIntegrationTests", code: 2)
            }
            response.append(contentsOf: buf[..<n])
            while let nl = response.firstIndex(of: 0x0A) {
                let line = Data(response[..<nl])
                response.removeSubrange(...nl)
                if let json = (try? JSONSerialization.jsonObject(with: line)) as? [String: Any],
                   json["request_id"] as? String == requestID
                {
                    return
                }
            }
        }
    }

    private func readAuditRecords(at path: String) throws -> [[String: Any]] {
        guard FileManager.default.fileExists(atPath: path) else { return [] }
        let content = try String(contentsOfFile: path, encoding: .utf8)
        return try content
            .split(whereSeparator: \.isNewline)
            .map(String.init)
            .filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
            .map { line in
                try XCTUnwrap(try JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any])
            }
    }

    private func terminateIfRunning(_ process: Process) {
        if process.isRunning {
            process.terminate()
        }
        process.waitUntilExit()
    }
}
