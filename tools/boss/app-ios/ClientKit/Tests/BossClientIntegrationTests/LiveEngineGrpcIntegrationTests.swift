import BossClientProtocol
import Darwin
import EngineFixtureReadiness
import Foundation
import GRPCCore
import GRPCNIOTransportHTTP2Posix
import GRPCProtobuf
import SQLite3
import Synchronization
import XCTest

@testable import BossClientKit

/// Hermetic Swift-to-Rust end-to-end tests against a real `engine_fixture_test`
/// binary over pinned-CA TLS and a local Unix operator socket.
///
/// Covers TLS pairing, concurrent multi-client streaming (`WatchEngineStatus`
/// and `WatchNavigator`), live DB-change deltas and `GetWorkItem`,
/// disconnect cursor-resume, `CoordinatorService` RPCs, `client_network_api`
/// kill-switch shutoff and recovery via `bossctl`, and immediate stream
/// termination on device revocation.
///
/// Note: `CoordinatorService.WatchConversation` requires a live coordinator
/// backend (tmux + ACP adapter + agent-host). Here we verify that without one,
/// the RPC surfaces a non-auth error (`FAILED_PRECONDITION` or `INTERNAL`) so
/// paired clients do not unpair; `CoordinatorStreamStore` cursor-resume and
/// reconnect are covered in `ChannelTLSTests`.
@MainActor
final class LiveEngineGrpcIntegrationTests: XCTestCase {
    private let identity = ClientIdentity(platform: "ios", version: "1.0.0-test")

    func testPairingConcurrentStreamsCursorResumeKillSwitchAndRevocation() async throws {
        let engine = try LiveEngineFixture()
        defer { engine.stop() }
        do {
            try await runScenario(engine)
        } catch {
            print("[e2e] FAILED with error: \(error)")
            print(engine.recentLog())
            throw error
        }
    }

    private func runScenario(_ engine: LiveEngineFixture) async throws {
        // 1. Seed product, wait for post-bind recovery via a real frontend RPC, then seed a
        //    running worker so startup orphan recovery cannot reap our fixture execution.
        print("[e2e] step 1: seed DB")
        try engine.seedProduct(id: "prod_e2e", name: "E2E Product", slug: "e2e-product")
        try engine.waitForFrontendReady()
        try engine.seedWorkingTask(
            id: "task_e2e_1",
            productID: "prod_e2e",
            name: "Initial working task",
            description: "Original brief markdown",
            executionID: "exec_e2e_1",
            runID: "run_e2e_1"
        )

        // 2. Pair two distinct devices over pinned-CA TLS using real single-use invites.
        print("[e2e] step 2a: create pairing invites via bossctl")
        let inviteA = try engine.createPairingInvite(name: "iPhone A")
        let inviteB = try engine.createPairingInvite(name: "iPhone B")
        let uriA = try PairingURI(parsing: inviteA)
        let uriB = try PairingURI(parsing: inviteB)
        XCTAssertNotNil(uriA.caCertificateDER, "engine managed TLS must embed its CA certificate")

        // Verify an untrusted client (system trust store, no pinned CA) is rejected.
        print("[e2e] step 2b: verify untrusted TLS rejected")
        let untrusted = BossChannelManager(
            credentials: EngineCredentials(
                endpoint: uriA.endpoint,
                caCertificateDER: nil,
                deviceID: "untrusted",
                bearerToken: "invalid",
                engineName: uriA.engineName
            ),
            identity: identity
        )
        do {
            try await untrusted.call(retry: .never) { _ in }
            XCTFail("expected TLS handshake failure without pinned CA")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .unavailable)
        }
        await untrusted.disconnect()

        print("[e2e] step 2c: redeem invites over pinned-CA TLS")
        let credentialsA = try await BossChannelManager.redeem(uriA, deviceName: "iPhone A", identity: identity)
        let credentialsB = try await BossChannelManager.redeem(uriB, deviceName: "iPhone B", identity: identity)
        XCTAssertNotEqual(credentialsA.deviceID, credentialsB.deviceID)

        // Reusing a redeemed invite must fail.
        do {
            _ = try await BossChannelManager.redeem(uriA, deviceName: "Replay", identity: identity)
            XCTFail("single-use invite should not redeem twice")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .unauthenticated)
        }

        let deviceIDs = try engine.listPairedDeviceIDs()
        XCTAssertEqual(deviceIDs, Set([credentialsA.deviceID, credentialsB.deviceID]))

        let channelA = BossChannelManager(credentials: credentialsA, identity: identity)
        let channelB = BossChannelManager(credentials: credentialsB, identity: identity)
        defer {
            Task {
                await channelA.disconnect()
                await channelB.disconnect()
            }
        }

        // 3. Open concurrent WatchEngineStatus and WatchNavigator streams on both clients.
        print("[e2e] step 3: open concurrent streams")
        let statusStoreA = makeStatusStore(channel: channelA)
        let statusStoreB = makeStatusStore(channel: channelB)
        let navFrameKindsA = FrameKindRecorder()
        let navStoreA = makeRecordingNavigatorStore(
            productID: "prod_e2e",
            sections: [.working, .ready],
            channel: channelA,
            recordedKinds: navFrameKindsA
        )
        let navStoreB = NavigatorStreamStore(productID: "prod_e2e", sections: [.working, .ready], channel: channelB)

        let statusTaskA = Task { await statusStoreA.run() }
        let statusTaskB = Task { await statusStoreB.run() }
        var navTaskA = Task { await navStoreA.run() }
        let navTaskB = Task { await navStoreB.run() }
        defer {
            statusTaskA.cancel()
            statusTaskB.cancel()
            navTaskA.cancel()
            navTaskB.cancel()
        }

        try await waitUntil("both clients reach live status and navigator streams") {
            statusStoreA.status == .live
                && statusStoreB.status == .live
                && navStoreA.status == .live
                && navStoreB.status == .live
                && navStoreA.projection.cards.map(\.rootID) == ["task_e2e_1"]
                && navStoreB.projection.cards.map(\.rootID) == ["task_e2e_1"]
        }

        // Verify GetWorkItem returns real DB data and owning root NavigatorCard over pinned-CA TLS.
        let itemA = try await Self.getWorkItem(id: "task_e2e_1", channel: channelA)
        XCTAssertEqual(itemA.workItemID, "task_e2e_1")
        XCTAssertEqual(itemA.title, "Initial working task")
        XCTAssertEqual(itemA.descriptionMarkdown, "Original brief markdown")
        XCTAssertEqual(itemA.card.section, .working)

        // Verify CoordinatorService unary RPCs succeed concurrently from both paired devices.
        async let instancesA = Self.listInstances(channel: channelA)
        async let instancesB = Self.listInstances(channel: channelB)
        async let historyA = Self.listHistory(channel: channelA)
        async let historyB = Self.listHistory(channel: channelB)
        let (instA, instB, histA, histB) = try await (instancesA, instancesB, historyA, historyB)
        XCTAssertEqual(instA.map(\.instanceID), ["main", "device:\(credentialsA.deviceID)"])
        XCTAssertEqual(instB.map(\.instanceID), ["main", "device:\(credentialsB.deviceID)"])
        XCTAssertTrue(histA.nextPageToken.isEmpty)
        XCTAssertTrue(histB.nextPageToken.isEmpty)

        // Verify WatchConversation without a live chat backend surfaces a non-auth
        // failure (FAILED_PRECONDITION or INTERNAL) so clients never unpair.
        do {
            try await channelA.call(retry: .never) { client in
                var request = Boss_Client_V1_WatchConversationRequest()
                request.instanceID = "main"
                try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                    .watchConversation(request) { response in
                        for try await _ in response.messages { break }
                    }
            }
            XCTFail("expected error when no chat backend is available in the sandbox")
        } catch let error as RPCError {
            XCTAssertTrue(
                error.code == .failedPrecondition || error.code == .internalError,
                "expected non-auth failure without a chat backend, got: \(error)"
            )
        }

        let chatStoreA = CoordinatorStreamStore(instanceID: "main", channel: channelA)
        let chatTaskA = Task { await chatStoreA.run() }
        try await waitUntil("chat stream reports failed without unpairing") {
            if case .failed = chatStoreA.status {
                return true
            }
            return false
        }
        chatTaskA.cancel()

        // 4. Stop client A's stream, mutate while A is offline, verify B receives the live
        //    delta, then restart the same `navStoreA` and verify catch-up arrives as a delta
        //    (not a full snapshot).
        print("[e2e] step 4: disconnect and cursor resume")
        let cursorBeforeDisconnect = navStoreA.projection.resumeCursor
        let priorEpoch = try XCTUnwrap(cursorBeforeDisconnect?.epochID)
        let priorSeq = try XCTUnwrap(cursorBeforeDisconnect?.seq)

        navTaskA.cancel()
        await navTaskA.value
        await channelA.disconnect()
        navFrameKindsA.clear()

        // Mutate the task through the real frontend RPC so the engine emits WorkInvalidated.
        try engine.updateWorkItemTitle(id: "task_e2e_1", title: "Updated working task")
        try await waitUntil("client B receives live title delta") {
            navStoreB.projection.cards.first(where: { $0.rootID == "task_e2e_1" })?.title == "Updated working task"
        }

        navTaskA = Task { await navStoreA.run() }
        try await waitUntil("client A resumes from cursor and catches up") {
            navStoreA.status == .live
                && navStoreA.projection.cards.first(where: { $0.rootID == "task_e2e_1" })?.title == "Updated working task"
        }
        let cursorAfterResume = navStoreA.projection.resumeCursor
        XCTAssertEqual(cursorAfterResume?.epochID, priorEpoch)
        XCTAssertGreaterThan(cursorAfterResume?.seq ?? 0, priorSeq)
        let resumeKinds = navFrameKindsA.snapshot()
        XCTAssertTrue(
            resumeKinds.contains("delta"),
            "expected delta catch-up after cursor resume, got frames: \(resumeKinds)"
        )
        XCTAssertFalse(
            resumeKinds.contains("snapshot"),
            "cursor resume should not fall back to a full snapshot, got frames: \(resumeKinds)"
        )

        // 5. Kill-switch shutoff via real bossctl cuts active streams and blocks new RPCs;
        //    re-enabling restores access.
        print("[e2e] step 5: kill switch off/on")
        try engine.runBossctl(["flags", "set", "client_network_api", "off"])
        try await waitUntil("both clients drop off live when client_network_api is disabled") {
            navStoreA.status != .live && navStoreB.status != .live
        }
        do {
            _ = try await Self.getWorkItem(id: "task_e2e_1", channel: channelA)
            XCTFail("expected remote RPC rejection while client_network_api is off")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .unavailable)
        }

        try engine.runBossctl(["flags", "set", "client_network_api", "on"])
        try await waitUntil("both clients recover to live after client_network_api is re-enabled") {
            navStoreA.status == .live
                && navStoreB.status == .live
                && statusStoreA.status == .live
                && statusStoreB.status == .live
        }

        // 6. Immediate stream termination on device revocation: A terminates with .unauthorized,
        //    while B remains live and continues receiving updates.
        print("[e2e] step 6: revoke device A")
        try engine.revokePairedDevice(deviceID: credentialsA.deviceID)
        try await waitUntil("revoked device A streams terminate immediately as unauthorized") {
            navStoreA.status == .unauthorized && statusStoreA.status == .unauthorized
        }
        XCTAssertEqual(navStoreB.status, .live)
        XCTAssertEqual(statusStoreB.status, .live)

        // Confirm subsequent RPCs from A are rejected while B keeps working.
        do {
            _ = try await Self.getWorkItem(id: "task_e2e_1", channel: channelA)
            XCTFail("revoked device must not succeed on GetWorkItem")
        } catch let error as RPCError {
            XCTAssertEqual(error.code, .unauthenticated)
        }

        try engine.updateWorkItemTitle(id: "task_e2e_1", title: "Post-revocation update")
        try await waitUntil("non-revoked device B still receives live updates") {
            navStoreB.projection.cards.first(where: { $0.rootID == "task_e2e_1" })?.title == "Post-revocation update"
        }
        let itemB = try await Self.getWorkItem(id: "task_e2e_1", channel: channelB)
        XCTAssertEqual(itemB.title, "Post-revocation update")
    }

    @MainActor
    private func makeRecordingNavigatorStore(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection],
        channel: BossChannelManager,
        recordedKinds: FrameKindRecorder
    ) -> NavigatorStreamStore {
        NavigatorStreamStore(projection: NavigatorProjection(), retrier: Retrier(policy: .untilCancelled)) { cursor, deliver in
            var request = Boss_Client_V1_WatchNavigatorRequest()
            request.productID = productID
            request.sections = sections
            if let cursor { request.resumeCursor = cursor }
            try await channel.withClient { [request] client in
                try await Boss_Client_V1_BoardService.Client(wrapping: client)
                    .watchNavigator(request) { response in
                        for try await frame in response.messages {
                            let kind: String
                            switch frame.body {
                            case .snapshot: kind = "snapshot"
                            case .delta: kind = "delta"
                            case .caughtUp: kind = "caughtUp"
                            case nil: kind = "empty"
                            }
                            recordedKinds.append(kind)
                            guard await deliver(frame) else { return }
                        }
                    }
            }
        }
    }

    @MainActor
    private func makeStatusStore(channel: BossChannelManager) -> StreamStore<SimpleStatusProjection> {
        StreamStore(projection: SimpleStatusProjection()) { _, deliver in
            try await channel.call(retry: .never) { client in
                try await Boss_Client_V1_SessionService.Client(wrapping: client)
                    .watchEngineStatus(Boss_Client_V1_WatchEngineStatusRequest()) { response in
                        for try await frame in response.messages {
                            guard await deliver(frame) else { break }
                        }
                    }
            }
        }
    }

    nonisolated private static func getWorkItem(
        id: String,
        channel: BossChannelManager
    ) async throws -> Boss_Client_V1_WorkItem {
        var request = Boss_Client_V1_GetWorkItemRequest()
        request.workItemID = id
        return try await channel.call(retry: .never) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).getWorkItem(request)
        }
    }

    nonisolated private static func listInstances(
        channel: BossChannelManager
    ) async throws -> [Boss_Client_V1_CoordinatorInstance] {
        try await channel.call(retry: .never) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                .listInstances(Boss_Client_V1_ListInstancesRequest())
                .instances
        }
    }

    nonisolated private static func listHistory(
        channel: BossChannelManager
    ) async throws -> Boss_Client_V1_ListHistoryResponse {
        try await channel.call(retry: .never) { client in
            try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                .listHistory(Boss_Client_V1_ListHistoryRequest())
        }
    }

    @MainActor
    private func waitUntil(
        _ description: String,
        timeout: Duration = .seconds(20),
        _ condition: @MainActor () -> Bool
    ) async throws {
        let deadline = ContinuousClock.now + timeout
        while !condition() {
            guard ContinuousClock.now < deadline else {
                throw NSError(domain: "LiveEngineGrpcIntegrationTests", code: 1, userInfo: [
                    NSLocalizedDescriptionKey: "timed out waiting for: \(description)",
                ])
            }
            try await Task.sleep(for: .milliseconds(25))
        }
    }
}

private final class FrameKindRecorder: Sendable {
    private let kinds = Mutex<[String]>([])
    func append(_ kind: String) { kinds.withLock { $0.append(kind) } }
    func clear() { kinds.withLock { $0.removeAll() } }
    func snapshot() -> [String] { kinds.withLock { $0 } }
}

private struct SimpleStatusProjection: StreamProjection {
    var latest: Boss_Client_V1_EngineStatus?
    var resumeCursor: Boss_Client_V1_Cursor? { nil }
    mutating func prepareForSubscription() { latest = nil }
    mutating func apply(_ frame: Boss_Client_V1_EngineStatus) -> StreamFrameOutcome {
        latest = frame
        return .caughtUp
    }
}

/// Manages a private `engine_fixture_test` process with loopback TLS client API enabled.
@MainActor
private final class LiveEngineFixture {
    let socketPath: String
    let grpcSocketPath: String
    let dbPath: String
    let bossctlPath: String
    private let logPath: String
    private let process = Process()
    private let log: FileHandle
    private let stdout: FileHandle

    init() throws {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_TMPDIR"])
        let runfiles = try XCTUnwrap(env["TEST_SRCDIR"])
        let subdir = "\(root)/live-grpc-\(UUID().uuidString.prefix(8))"
        try FileManager.default.createDirectory(atPath: subdir, withIntermediateDirectories: true)

        socketPath = "\(subdir)/live.sock"
        grpcSocketPath = "\(subdir)/live.grpc.sock"
        dbPath = "\(subdir)/live.db"
        logPath = "\(subdir)/engine.log"
        bossctlPath = "\(runfiles)/_main/tools/boss/bossctl/bossctl"
        FileManager.default.createFile(atPath: logPath, contents: nil)
        log = try FileHandle(forWritingTo: URL(fileURLWithPath: logPath))

        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: "\(runfiles)/_main/tools/boss/engine/core/engine_fixture_test")
        process.arguments = ["--socket-path", socketPath]
        var environment = env
        for key in ["BOSS_EVENTS_SOCKET", "BOSS_DB_PATH", "BOSS_PID_PATH", "BOSS_CONTROL_TOKEN_PATH"] {
            environment.removeValue(forKey: key)
        }
        environment["BOSS_CLIENT_LISTEN"] = "127.0.0.1:0"
        process.environment = environment
        process.standardOutput = output
        process.standardError = log
        try process.run()
        stdout = output.fileHandleForReading
        try output.fileHandleForWriting.close()

        do {
            try EngineFixtureReadiness.waitForListening(socket: socketPath, output: stdout)
            // Confirm the local gRPC socket is accepting before returning.
            try Self.waitForFile(path: grpcSocketPath)
        } catch {
            stop()
            let logText = (try? String(contentsOfFile: logPath, encoding: .utf8)) ?? "engine log unavailable"
            throw NSError(domain: "LiveEngineFixture", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "\(error.localizedDescription)\n\(logText)",
            ])
        }
    }

    func stop() {
        if process.isRunning { process.terminate() }
        process.waitUntilExit()
        try? stdout.close()
        try? log.close()
    }

    func recentLog() -> String {
        guard let text = try? String(contentsOfFile: logPath, encoding: .utf8) else {
            return "[e2e] engine log unavailable"
        }
        return text.split(separator: "\n").suffix(40).joined(separator: "\n")
    }

    func createPairingInvite(name: String) throws -> String {
        let data = try runBossctlData(["--json", "devices", "pair", "--name", name])
        let json = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        guard let uri = json?["pairing_uri"] as? String else {
            throw NSError(domain: "BossctlParse", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "missing pairing_uri in \(String(decoding: data, as: UTF8.self))",
            ])
        }
        return uri
    }

    func listPairedDeviceIDs() throws -> Set<String> {
        let data = try runBossctlData(["--json", "devices", "list"])
        let json = try JSONSerialization.jsonObject(with: data)
        if let list = json as? [[String: Any]] {
            return Set(list.compactMap { $0["device_id"] as? String })
        }
        if let dict = json as? [String: Any], let list = dict["devices"] as? [[String: Any]] {
            return Set(list.compactMap { $0["device_id"] as? String })
        }
        throw NSError(domain: "BossctlParse", code: 2, userInfo: [
            NSLocalizedDescriptionKey: "unexpected devices list JSON: \(String(decoding: data, as: UTF8.self))",
        ])
    }

    func revokePairedDevice(deviceID: String) throws {
        try runBossctl(["--json", "devices", "revoke", deviceID])
    }

    func runBossctl(_ arguments: [String]) throws {
        _ = try runBossctlData(arguments)
    }

    private func runBossctlData(_ arguments: [String]) throws -> Data {
        let cmd = Process()
        let out = Pipe()
        let err = Pipe()
        cmd.executableURL = URL(fileURLWithPath: bossctlPath)
        cmd.arguments = ["--socket-path", socketPath, "--no-retry"] + arguments
        cmd.standardOutput = out
        cmd.standardError = err
        try cmd.run()
        cmd.waitUntilExit()
        let stdoutData = out.fileHandleForReading.readDataToEndOfFile()
        guard cmd.terminationStatus == 0 else {
            let stdoutText = String(decoding: stdoutData, as: UTF8.self)
            let stderrText = String(decoding: err.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            throw NSError(domain: "BossctlFailure", code: Int(cmd.terminationStatus), userInfo: [
                NSLocalizedDescriptionKey: "bossctl \(arguments.joined(separator: " ")) failed (\(cmd.terminationStatus)): \(stdoutText) \(stderrText)",
            ])
        }
        return stdoutData
    }

    func waitForFrontendReady() throws {
        let requestID = UUID().uuidString
        let payload: [String: Any] = [
            "request_id": requestID,
            "payload": ["type": "list_products"],
        ]
        var data = try JSONSerialization.data(withJSONObject: payload)
        data.append(0x0A)
        let deadline = Date().addingTimeInterval(15)
        while Date() < deadline {
            if let reply = try? sendFrontendLine(data, matchingRequestID: requestID), reply.contains("prod_e2e") {
                return
            }
            Thread.sleep(forTimeInterval: 0.05)
        }
        throw NSError(domain: "LiveEngineFixture", code: 3, userInfo: [
            NSLocalizedDescriptionKey: "timed out waiting for frontend list_products to report prod_e2e",
        ])
    }

    func seedProduct(id: String, name: String, slug: String) throws {
        try sql("""
            INSERT INTO products(id,name,slug,status,created_at,updated_at,auto_pr_maintenance_enabled)
            VALUES ('\(id)','\(name)','\(slug)','active','100','100',0);
            """)
    }

    func seedWorkingTask(
        id: String,
        productID: String,
        name: String,
        description: String,
        executionID: String,
        runID: String
    ) throws {
        let now = Int64(Date().timeIntervalSince1970)
        try sql("""
            INSERT INTO tasks(id,product_id,kind,name,description,status,autostart,created_at,updated_at)
            VALUES ('\(id)','\(productID)','chore','\(name)','\(description)','active',0,'\(now)','\(now)');
            INSERT INTO work_executions(id,work_item_id,kind,status,repo_remote_url,created_at)
            VALUES ('\(executionID)','\(id)','task_implementation','running','','\(now)');
            INSERT INTO work_runs(id,execution_id,agent_id,status,created_at)
            VALUES ('\(runID)','\(executionID)','fixture','active','\(now)');
            """)
    }

    /// Sends an `update_work_item` request over the engine's frontend Unix socket so
    /// the engine persists the change and publishes `WorkInvalidated` onto the broker.
    func updateWorkItemTitle(id: String, title: String) throws {
        let requestID = UUID().uuidString
        let payload: [String: Any] = [
            "request_id": requestID,
            "payload": [
                "type": "update_work_item",
                "id": id,
                "patch": ["name": title],
            ],
        ]
        var data = try JSONSerialization.data(withJSONObject: payload)
        data.append(0x0A)
        let reply = try sendFrontendLine(data, matchingRequestID: requestID)
        guard reply.contains("work_item_updated") else {
            throw NSError(domain: "FrontendRPC", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "update_work_item failed: \(reply)",
            ])
        }
    }

    private func sendFrontendLine(_ line: Data, matchingRequestID requestID: String) throws -> String {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw POSIXError(.EIO) }
        defer { Darwin.close(fd) }

        var timeout = timeval(tv_sec: 5, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(socketPath.utf8)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard bytes.count < maxLen else { throw POSIXError(.ENAMETOOLONG) }
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: UInt8.self, capacity: maxLen) { dest in
                for (i, byte) in bytes.enumerated() { dest[i] = byte }
                dest[bytes.count] = 0
            }
        }
        let len = socklen_t(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, len)
            }
        }
        guard rc == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }

        try line.withUnsafeBytes { raw in
            var sent = 0
            while sent < raw.count {
                let n = Darwin.write(fd, raw.baseAddress!.advanced(by: sent), raw.count - sent)
                guard n > 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
                sent += n
            }
        }

        // Skip the initial `hello` frame (and any pushed events) until our request_id replies.
        var pending = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while true {
            if let newline = pending.firstIndex(of: 0x0A) {
                let frame = String(decoding: pending[..<newline], as: UTF8.self)
                pending.removeSubrange(...newline)
                if frame.contains(requestID) { return frame }
                continue
            }
            let n = Darwin.read(fd, &buffer, buffer.count)
            guard n > 0 else {
                throw NSError(domain: "FrontendRPC", code: 2, userInfo: [
                    NSLocalizedDescriptionKey: "frontend socket closed before replying to \(requestID)",
                ])
            }
            pending.append(buffer, count: n)
        }
    }

    private func sql(_ statements: String) throws {
        var connection: OpaquePointer?
        guard sqlite3_open_v2(dbPath, &connection, SQLITE_OPEN_READWRITE, nil) == SQLITE_OK, let connection else {
            throw NSError(domain: "LiveEngineFixtureSQL", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "failed to open \(dbPath)",
            ])
        }
        defer { sqlite3_close(connection) }
        sqlite3_busy_timeout(connection, 5000)
        guard sqlite3_exec(connection, "BEGIN IMMEDIATE;\n\(statements)\n;COMMIT;", nil, nil, nil) == SQLITE_OK else {
            throw NSError(domain: "LiveEngineFixtureSQL", code: 2, userInfo: [
                NSLocalizedDescriptionKey: String(cString: sqlite3_errmsg(connection)),
            ])
        }
    }

    private static func waitForFile(path: String) throws {
        let deadline = Date().addingTimeInterval(10)
        while !FileManager.default.fileExists(atPath: path) {
            guard Date() < deadline else {
                throw NSError(domain: "LiveEngineFixture", code: 2, userInfo: [
                    NSLocalizedDescriptionKey: "timed out waiting for \(path)",
                ])
            }
            Thread.sleep(forTimeInterval: 0.025)
        }
    }
}
