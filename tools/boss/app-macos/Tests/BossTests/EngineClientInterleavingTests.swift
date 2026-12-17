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

    func testANewConnectionsOvertakingEventsWaitForItsConnectedEvent() {
        var queue = EngineEventQueue()
        queue.append(.disconnected, lane: .ordered)
        queue.holdOvertaking()
        queue.append(.error(message: "reply", requestId: nil), lane: .overtaking)
        queue.append(.connected, lane: .ordered)
        XCTAssertEqual(queue.pop().flatMap(label), "disconnected")
        guard case .connected = queue.pop() else { return XCTFail("expected .connected") }
        XCTAssertEqual(queue.pop().flatMap(label), "reply")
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

    /// A board requested while disconnected must not reach the engine before
    /// the registration that lets it be fragmented, even while `.connected` is
    /// still waiting on the old connection's decode backlog. Replies that
    /// overtake on the new connection still arrive after that `.connected`.
    func testAReconnectRegistersBeforeQueuedReadsAndHoldsOvertakingRepliesBack() throws {
        let session = try Session()
        defer { session.close() }
        let unblock = DispatchSemaphore(value: 0)
        let decoding = expectation(description: "old bulk decode started")
        session.client.setDecodeHookForTesting { data in
            guard data.range(of: Data("bulk".utf8)) != nil else { return }
            decoding.fulfill()
            unblock.wait()
        }
        let seen = OSAllocatedUnfairLock(initialState: [String]())
        session.client.onEvent = { event in
            let name: String? = if case .connected = event { "connected" } else { label(event) }
            if let name { seen.withLock { $0.append(name) } }
        }
        let waitForSeen = { (count: Int, timeout: TimeInterval) -> [String] in
            let deadline = Date().addingTimeInterval(timeout)
            while seen.withLock({ $0.count }) < count, Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.001))
            }
            return seen.withLock { $0 }
        }
        session.send("=", error("bulk"))
        wait(for: [decoding], timeout: 5)
        session.peer.close()
        // Queued while there is no connection.
        let deadline = Date().addingTimeInterval(5)
        while session.client.isReachable, Date() < deadline { usleep(1_000) }
        session.client.sendGetWorkTree(productId: "p", flow: .coldStart, delta: false)

        let second = try XCTUnwrap(session.server.accept(timeout: 10))
        defer { second.close() }
        for expected in ["register_capabilities", "get_work_tree"] {
            let line = try XCTUnwrap(second.readLine(timeout: 5, includingRegistration: true))
            let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: line) as? [String: Any])
            let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
            XCTAssertEqual(payload["type"] as? String, expected)
        }
        second.sendBytes(Data("!".utf8) + error("new reply") + Data("\n".utf8))
        XCTAssertEqual(waitForSeen(1, 0.3), [])
        unblock.signal()
        XCTAssertEqual(waitForSeen(4, 5), ["bulk", "disconnected", "connected", "new reply"])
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

    /// Boards and usage reports sent back to back, faster than they decode,
    /// with a small reply between them, by an engine that honours a hold.
    /// Prints the most the client held of each kind of undecoded data and how
    /// late the small replies were. `BOSS_FRAME_BOARD_MB`,
    /// `BOSS_FRAME_USAGE_MB` and `BOSS_FRAME_ROUNDS` set the load; the
    /// defaults put it over a small limit so that holds happen.
    func testASustainedBacklogStaysWithinTheDecodeBounds() throws {
        let environment = ProcessInfo.processInfo.environment
        let number = { (key: String, fallback: Int) in environment[key].flatMap(Int.init) ?? fallback }
        let board = boardFrame(bytes: number("BOSS_FRAME_BOARD_MB", 1) << 20)
        let usage = try usageFrame(bytes: number("BOSS_FRAME_USAGE_MB", 1) << 20)
        let rounds = number("BOSS_FRAME_ROUNDS", 3)
        let limit =
            environment["BOSS_FRAME_BOARD_MB"] == nil ? 1 << 20 : EngineClient.maxPendingDecodeBytes
        let session = try Session(pendingDecodeByteLimit: limit)
        defer { session.close() }
        let held = OSAllocatedUnfairLock(initialState: (now: false, count: 0))
        let closed = OSAllocatedUnfairLock(initialState: false)
        DispatchQueue.global().async {
            while !closed.withLock({ $0 }) {
                guard let line = session.peer.readLine(timeout: 0.1) else { continue }
                if line == Data("~hold".utf8) { held.withLock { $0 = (true, $0.count + 1) } }
                if line == Data("~release".utf8) { held.withLock { $0.now = false } }
            }
        }
        defer { closed.withLock { $0 = true } }
        let sent = OSAllocatedUnfairLock(initialState: [String: ContinuousClock.Instant]())
        let small = { (name: String) in
            sent.withLock { $0[name] = .now }
            session.send("!", self.error(name, padding: 20_000))
        }
        DispatchQueue.global().async {
            for round in 0..<rounds {
                for (index, frame) in [board, usage].enumerated() {
                    // As the engine does, stop the ordered lane while held and
                    // keep sending the frames that overtake it.
                    var waits = 0
                    while held.withLock({ $0.now }) {
                        small("held \(round).\(index).\(waits)")
                        waits += 1
                        usleep(250_000)
                    }
                    session.sendFragments(frame)
                    small("sent \(round).\(index)")
                }
            }
            small("last")
        }
        let deadline = Date().addingTimeInterval(600)
        var names: [String] = []
        while names.filter({ ["board", "usage"].contains($0) }).count < 2 * rounds || !names.contains("last"),
            Date() < deadline
        {
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
            names = session.waitForEvents(0)
        }
        XCTAssertEqual(names.filter { ["board", "usage"].contains($0) }.count, 2 * rounds)

        let delivered = session.deliveryTimes(of: sent.withLock { Set($0.keys) })
        let latencies = sent.withLock { sent in
            sent.compactMap { name, at in delivered[name].map { $0 - at } }
        }.sorted()
        XCTAssertEqual(latencies.count, sent.withLock { $0.count })
        let peaks = session.client.bufferPeaksForTesting()
        print(
            "limit=\(limit) board=\(board.count) usage=\(usage.count) rounds=\(rounds) "
                + "peakOrdered=\(peaks.ordered) peakOvertaking=\(peaks.overtaking) peakPartial=\(peaks.partial) "
                + "holds=\(held.withLock { $0.count }) smallReplies=\(latencies.count) "
                + "median=\(latencies[latencies.count / 2]) worst=\(latencies[latencies.count - 1])")
        XCTAssertGreaterThan(held.withLock { $0.count }, 0, "the load did not reach the limit")
        XCTAssertLessThanOrEqual(peaks.partial, max(board.count, usage.count))
        // The ordered bound pauses reads at twice the limit; the frame and
        // socket read that cross it are on top.
        XCTAssertLessThanOrEqual(peaks.ordered, 2 * limit + max(board.count, usage.count) + 65_536)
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
    let server: TestSocketServer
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

    /// Delivery times of the named events, where each name is delivered once.
    func deliveryTimes(of names: Set<String>) -> [String: ContinuousClock.Instant] {
        deliveries.withLock {
            Dictionary(uniqueKeysWithValues: $0.filter { names.contains($0.name) }.map { ($0.name, $0.at) })
        }
    }
}
