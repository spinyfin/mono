import XCTest
import os
@testable import Boss

/// Drives a real `EngineClient` over a Unix socket with the units an
/// interleaving engine sends (`tools/boss/engine/frame-lanes`).
final class EngineClientInterleavingTests: XCTestCase {
    func testAnOvertakingFrameInsideAFragmentedOneLeavesBothIntact() throws {
        let session = try Session()
        defer { session.close() }
        let big = error("big", padding: 40_000)
        session.send("+", big.prefix(15_000))
        session.send("!", error("small"))
        session.send("+", big.dropFirst(15_000).prefix(15_000))
        session.send("=", big.dropFirst(30_000))
        session.send("", error("plain"))
        XCTAssertEqual(session.waitForEvents(3), ["small", "big", "plain"])
    }

    func testSmallFramesArriveWhileABulkFrameIsStillDecoding() throws {
        let session = try Session()
        defer { session.close() }
        let decoding = expectation(description: "bulk decode started")
        let unblock = DispatchSemaphore(value: 0)
        session.client.setDecodeHookForTesting { data in
            guard data.range(of: Data("bulk".utf8)) != nil else { return }
            decoding.fulfill()
            unblock.wait()
        }
        session.send("=", error("bulk"))
        wait(for: [decoding], timeout: 5)
        session.send("!", error("reply"))
        session.send("!", engineRequest("req-1"))
        let early = session.waitForEvents(2)
        // The connection drops with the bulk frame undecoded: its reply is
        // still delivered, and the disconnect still comes last.
        session.peer.close()
        unblock.signal()
        XCTAssertEqual(early, ["reply", "req-1"])
        XCTAssertEqual(session.waitForEvents(4), ["reply", "req-1", "bulk", "disconnected"])
    }

    func testWaitingOvertakingEventsAreDeliveredBeforeWaitingOrderedOnes() {
        var queue = EngineEventQueue()
        queue.append(.error(message: "first", requestId: nil), lane: .ordered)
        queue.append(.error(message: "second", requestId: nil), lane: .ordered)
        XCTAssertEqual(queue.pop().flatMap(label), "first")
        queue.append(.error(message: "reply 1", requestId: nil), lane: .overtaking)
        queue.append(.error(message: "reply 2", requestId: nil), lane: .overtaking)
        XCTAssertEqual(queue.pop().flatMap(label), "reply 1")
        queue.dropDelivered()
        XCTAssertEqual(queue.pop().flatMap(label), "reply 2")
        XCTAssertEqual(queue.pop().flatMap(label), "second")
        XCTAssertNil(queue.pop())
    }

    func testADecodeBacklogHoldsOnlyTheOrderedLane() throws {
        let session = try Session(pendingDecodeByteLimit: 4_096)
        defer { session.close() }
        let unblock = DispatchSemaphore(value: 0)
        session.client.setDecodeHookForTesting { data in
            if data.range(of: Data("bulk".utf8)) != nil { unblock.wait() }
        }
        session.send("=", error("bulk", padding: 6_000))
        XCTAssertEqual(session.peer.readLine(timeout: 5), Data("~hold".utf8))
        session.send("!", error("reply"))
        XCTAssertEqual(session.waitForEvents(1), ["reply"])
        unblock.signal()
        XCTAssertEqual(session.peer.readLine(timeout: 5), Data("~release".utf8))
        XCTAssertEqual(session.waitForEvents(2), ["reply", "bulk"])
    }

    /// An engine that does not interleave would answer a hold with an error.
    func testADecodeBacklogSendsNothingToAnEngineThatDoesNotInterleave() throws {
        let session = try Session(pendingDecodeByteLimit: 4_096)
        defer { session.close() }
        let unblock = DispatchSemaphore(value: 0)
        session.client.setDecodeHookForTesting { data in
            if data.range(of: Data("bulk".utf8)) != nil { unblock.wait() }
        }
        session.send("", error("bulk", padding: 6_000))
        XCTAssertNil(session.peer.readLine(timeout: 0.5))
        session.send("", error("next"))
        unblock.signal()
        XCTAssertEqual(session.waitForEvents(2), ["bulk", "next"])
    }

    /// Latency of small frames that the engine has ready while a board and a
    /// token-usage report are in flight, from that moment to delivery on the
    /// main actor. `BOSS_FRAME_BOARD_MB` and `BOSS_FRAME_USAGE_MB` set the
    /// sizes; the defaults only check the order.
    func testSmallFramesOvertakeABoardAndAUsageReport() throws {
        let environment = ProcessInfo.processInfo.environment
        let megabytes = { (key: String, fallback: Int) in (environment[key].flatMap(Int.init) ?? fallback) << 20 }
        let board = boardFrame(bytes: megabytes("BOSS_FRAME_BOARD_MB", 2))
        let usage = try usageFrame(bytes: megabytes("BOSS_FRAME_USAGE_MB", 1))
        let small = ["during transfer", "during decode"].map { error($0, padding: 20_000) }
        for interleaved in [false, true] {
            let session = try Session()
            defer { session.close() }
            let start = ContinuousClock.now
            let transferred = OSAllocatedUnfairLock(initialState: start)
            // Not on this thread: it is the main one, which delivers events.
            DispatchQueue.global().async {
                if interleaved {
                    session.sendFragments(board, overtakenBy: small[0])
                    session.sendFragments(usage)
                    transferred.withLock { $0 = .now }
                    session.send("!", small[1])
                } else {
                    session.send("", board)
                    session.send("", usage)
                    transferred.withLock { $0 = .now }
                    session.send("", small[0])
                    session.send("", small[1])
                }
            }
            let order = session.waitForEvents(4, timeout: 120)
            let delivered = session.deliveryTimes()
            let ready = ["during decode": transferred.withLock { $0 }]
            for name in order {
                print("interleaved=\(interleaved) \(name): \(delivered[name]! - ready[name, default: start])")
            }
            if interleaved {
                XCTAssertEqual(order.first, "during transfer")
                XCTAssertEqual(order.filter { ["board", "usage"].contains($0) }, ["board", "usage"])
            } else {
                XCTAssertEqual(order, ["board", "usage", "during transfer", "during decode"])
            }
        }
    }

    // MARK: - Frames

    private func error(_ message: String, padding: Int = 0) -> Data {
        let pad = String(repeating: "x", count: padding)
        return Data(#"{"pad":"\#(pad)","payload":{"type":"error","message":"\#(message)"}}"#.utf8)
    }

    private func engineRequest(_ id: String) -> Data {
        Data(#"{"payload":{"type":"engine_request","request_id":"\#(id)","request":{"kind":"list_hosted_panes"}}}"#.utf8)
    }

    private func boardFrame(bytes: Int) -> Data {
        let line = #"Rework the \"queue\" so that `pop` is O(1).\nSee tools/boss/engine/app/src/app.rs.\n"#
        let description = String(repeating: line, count: 8)
        var frame = Data(
            #"{"payload":{"type":"work_tree","product":{"id":"p","name":"P","slug":"p","description":"","status":"active","created_at":"1","updated_at":"1"},"projects":[],"chores":[],"tasks":["#.utf8
        )
        var index = 0
        while frame.count < bytes {
            if index > 0 { frame.append(UInt8(ascii: ",")) }
            frame.append(Data(
                #"{"id":"task_\#(index)","product_id":"p","kind":"task","name":"Task \#(index)","description":"\#(description)","status":"done","priority":"medium","ordinal":\#(index),"created_at":"1790000000","updated_at":"1790000000","pr_url":"https://github.com/example/boss/pull/\#(index)"}"#.utf8
            ))
            index += 1
        }
        frame.append(Data("]}}".utf8))
        return frame
    }

    private func usageFrame(bytes: Int) throws -> Data {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let node = TaskUsageNode(
            taskId: "task", chainRootId: "task", direct: .empty, isChainRoot: true, kind: "chore",
            name: "Add dark mode", productId: "p", runsOutsideWindow: 0, status: "done", bySpendClass: [],
            executions: [], revisions: [], completedAtEpochS: 20, effortCurrent: "medium", inclusive: .empty,
            prUrl: nil, projectId: nil, reasoningCurrent: nil, shortId: 1
        )
        let count = try max(1, bytes / encoder.encode(node).count)
        let report = TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 0, runsPartial: 0, runsTotal: 0, runsUnmeasured: 0, runsZero: 0,
                byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 1, overall: .empty, runCap: 5_000, sinceEpochS: 1, spansCaptureBoundary: false,
            truncated: false, untilEpochS: 2, dimensionValues: [], groupBy: [], groups: [], pricingGaps: [],
            taskless: [], tasks: Array(repeating: node, count: count)
        )
        return try Data(#"{"payload":{"type":"token_usage_rows","report":"#.utf8) + encoder.encode(report) + Data("}}".utf8)
    }
}

/// What a test calls an event; `nil` for those it does not look at.
private func label(_ event: EngineEvent) -> String? {
    switch event {
    case .error(let message, _): message
    case .engineRequest(let requestId, _): requestId
    case .workTree: "board"
    case .tokenUsageRows: "usage"
    case .disconnected: "disconnected"
    default: nil
    }
}

/// One client connected to a peer that the test controls.
private final class Session: @unchecked Sendable {
    private typealias Delivery = (name: String, at: ContinuousClock.Instant)

    let client: EngineClient
    let peer: TestSocketServer.Peer
    private let server: TestSocketServer
    private let path: String
    private let deliveries: OSAllocatedUnfairLock<[Delivery]>

    init(pendingDecodeByteLimit: Int = EngineClient.maxPendingDecodeBytes) throws {
        let directory = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        let path = "\(directory)/boss-\(UUID().uuidString.prefix(8)).sock"
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path, pendingDecodeByteLimit: pendingDecodeByteLimit)
        let deliveries = OSAllocatedUnfairLock(initialState: [Delivery]())
        let connected = XCTestExpectation(description: "connected")
        client.onEvent = { event in
            if case .connected = event { connected.fulfill() }
            guard let name = label(event) else { return }
            deliveries.withLock { $0.append((name, .now)) }
        }
        client.start()
        peer = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertEqual(XCTWaiter.wait(for: [connected], timeout: 5), .completed)
        self.client = client
        self.server = server
        self.path = path
        self.deliveries = deliveries
    }

    func close() {
        client.stop()
        peer.close()
        unlink(path)
    }

    /// Write one unit: its marker, its bytes and a newline.
    func send(_ marker: String, _ bytes: Data) {
        peer.sendBytes(Data(marker.utf8) + bytes + Data("\n".utf8))
    }

    /// Write `frame` in the engine's 64 KiB fragments, with `small` after the first.
    func sendFragments(_ frame: Data, overtakenBy small: Data? = nil) {
        var rest = frame[...]
        while rest.count > 65_536 {
            send("+", rest.prefix(65_536))
            rest = rest.dropFirst(65_536)
            if rest.startIndex == frame.startIndex + 65_536, let small { send("!", small) }
        }
        send("=", rest)
    }

    /// Names of the events delivered so far, once there are `count` of them.
    func waitForEvents(_ count: Int, timeout: TimeInterval = 5) -> [String] {
        let deadline = Date().addingTimeInterval(timeout)
        while deliveries.withLock({ $0.count }) < count, Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.001))
        }
        return deliveries.withLock { $0.map(\.name) }
    }

    func deliveryTimes() -> [String: ContinuousClock.Instant] {
        deliveries.withLock { Dictionary(uniqueKeysWithValues: $0.map { ($0.name, $0.at) }) }
    }
}
