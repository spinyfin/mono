import XCTest
@testable import Boss

/// Covers the deterministic pieces of the task-population timing
/// diagnostics: the record JSON contract, the JSONL/ring log,
/// and the [[PopulationTiming]] coordinator's issue→reply and decode→apply
/// matching — including the cold-start double-fetch signal (per-product
/// sequence + since-last gap). The live socket decode, the @MainActor
/// apply, and the SwiftUI render tick are exercised in the running app;
/// these tests pin the logic that decides *what* gets recorded.
final class PopulationTimingDiagnosticsTests: XCTestCase {

    /// Controllable monotonic clock for deterministic duration math.
    private final class Clock: @unchecked Sendable {
        var nanos: UInt64 = 0
    }

    private func makeCoordinator(
        _ clock: Clock
    ) -> (PopulationTiming, PopulationTimingLog) {
        let log = PopulationTimingLog(directory: nil, capacity: 100)
        let coord = PopulationTiming(
            log: log,
            nowNanos: { clock.nanos },
            wallClockMs: { 1_700_000_000_000 }
        )
        return (coord, log)
    }

    private func records(_ log: PopulationTimingLog, segment: String) -> [PopulationTimingRecord] {
        log.snapshot().filter { $0.segment == segment }
    }

    // MARK: - Record JSON contract

    func testRecordJSONUsesSnakeCaseAndOmitsNilFields() throws {
        var rec = PopulationTimingRecord(
            tsEpochMs: 1_700_000_000_000,
            flow: PopulationFlow.coldStart.rawValue,
            productId: "boss",
            segment: PopulationSegment.decode,
            durationMs: 15.5
        )
        rec.fetchSeq = 2
        rec.productFetchCount = 2
        rec.payloadBytes = 6_260_000
        rec.tasks = 933
        rec.revisions = 538
        rec.chores = 975
        rec.items = 1_908

        let data = try JSONEncoder().encode(rec)
        let json = try XCTUnwrap(String(data: data, encoding: .utf8))
        XCTAssertTrue(json.contains("\"ts_epoch_ms\""))
        XCTAssertTrue(json.contains("\"product_id\""))
        XCTAssertTrue(json.contains("\"duration_ms\""))
        XCTAssertTrue(json.contains("\"fetch_seq\""))
        XCTAssertTrue(json.contains("\"payload_bytes\""))
        // Nil optionals are omitted, not emitted as null.
        XCTAssertFalse(json.contains("\"since_last_ms\""))
        XCTAssertFalse(json.contains("\"column\""))
        XCTAssertFalse(json.contains("null"))

        let decoded = try JSONDecoder().decode(PopulationTimingRecord.self, from: data)
        XCTAssertEqual(decoded, rec)
    }

    // MARK: - Log ring buffer

    func testLogRingEvictsOldestAndKeepsOrder() {
        let log = PopulationTimingLog(directory: nil, capacity: 3)
        for i in 0..<5 {
            log.record(makeRecord(tsEpochMs: Int64(i), productId: "p\(i)"))
        }
        let snap = log.snapshot()
        XCTAssertEqual(snap.count, 3)
        XCTAssertEqual(snap.map(\.productId), ["p2", "p3", "p4"])
    }

    func testLogRecentFiltersBySince() {
        let log = PopulationTimingLog(directory: nil, capacity: 10)
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        log.record(makeRecord(tsEpochMs: nowMs - 600_000, productId: "old"))
        log.record(makeRecord(tsEpochMs: nowMs - 60_000, productId: "recent"))
        let lastFiveMin = log.recent(since: Date().addingTimeInterval(-300))
        XCTAssertEqual(lastFiveMin.map(\.productId), ["recent"])
    }

    // MARK: - fetch_issued + duplicate-fetch visibility

    func testFetchIssuedIncrementsSeqAndFlagsDoubleFetch() {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)

        clock.nanos = 1_000_000                // 1 ms
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "a")
        clock.nanos = 1_100_000                // +0.1 ms — the cold-start double fetch
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "b")

        let issues = records(log, segment: PopulationSegment.fetchIssued)
        XCTAssertEqual(issues.count, 2)
        XCTAssertEqual(issues[0].fetchSeq, 1)
        XCTAssertEqual(issues[0].productFetchCount, 1)
        XCTAssertNil(issues[0].sinceLastMs)          // first issue has no predecessor
        XCTAssertEqual(issues[1].fetchSeq, 2)
        XCTAssertEqual(issues[1].productFetchCount, 2)
        XCTAssertEqual(try XCTUnwrap(issues[1].sinceLastMs), 0.1, accuracy: 0.0001)
    }

    func testFetchCountIsPerProduct() {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "a")
        coord.fetchIssued(productId: "flunge", flow: .productSwitch, requestId: "b")
        coord.fetchIssued(productId: "boss", flow: .productSwitch, requestId: "c")
        let issues = records(log, segment: PopulationSegment.fetchIssued)
        XCTAssertEqual(issues.map(\.productFetchCount), [1, 1, 2])
    }

    // MARK: - request + decode segments

    func testWorkTreeDecodedLogsRequestAndDecodeWithCounts() throws {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)

        clock.nanos = 1_000_000                // send at 1 ms
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "a")

        let ctx = coord.workTreeDecoded(
            productId: "boss",
            requestId: "a",
            lineRecvNanos: 5_000_000,          // reply received at 5 ms → request = 4 ms
            decodeEndNanos: 6_500_000,         // decode ends at 6.5 ms → decode = 1.5 ms
            payloadBytes: 6_260_000,
            projects: 50,
            tasks: 933,
            revisions: 538,
            chores: 975,
            taskRuntimes: 1_908,
            dependencies: 646
        )

        XCTAssertEqual(ctx.flow, .coldStart)
        XCTAssertEqual(ctx.seq, 1)
        XCTAssertEqual(ctx.items, 1_908)

        let req = try XCTUnwrap(records(log, segment: PopulationSegment.request).first)
        XCTAssertEqual(req.durationMs, 4.0, accuracy: 0.0001)
        XCTAssertEqual(req.fetchSeq, 1)
        XCTAssertEqual(req.flow, "cold_start")

        let dec = try XCTUnwrap(records(log, segment: PopulationSegment.decode).first)
        XCTAssertEqual(dec.durationMs, 1.5, accuracy: 0.0001)
        XCTAssertEqual(dec.payloadBytes, 6_260_000)
        XCTAssertEqual(dec.tasks, 933)
        XCTAssertEqual(dec.revisions, 538)
        XCTAssertEqual(dec.chores, 975)
        XCTAssertEqual(dec.items, 1_908)
    }

    func testUnmatchedReplyIsTaggedUnknownWithNoRequestLine() {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)

        let ctx = coord.workTreeDecoded(
            productId: "ghost",
            requestId: "nobody",
            lineRecvNanos: 5_000_000,
            decodeEndNanos: 6_000_000,
            payloadBytes: 10,
            projects: 0, tasks: 0, revisions: 0, chores: 0,
            taskRuntimes: 0, dependencies: 0
        )
        XCTAssertEqual(ctx.flow, .unknown)
        XCTAssertEqual(ctx.seq, 0)
        // No matching send → no request line, but decode is still recorded.
        XCTAssertTrue(records(log, segment: PopulationSegment.request).isEmpty)
        XCTAssertEqual(records(log, segment: PopulationSegment.decode).count, 1)
        XCTAssertEqual(records(log, segment: PopulationSegment.decode).first?.flow, "unknown")
    }

    // MARK: - Matching by request id

    func testRepliesMatchTheirOwnRequestInAnyOrder() {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)

        clock.nanos = 1_000_000
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "a")
        clock.nanos = 2_000_000
        coord.fetchIssued(productId: "boss", flow: .itemRefetch, requestId: "b")

        decode(coord, requestId: "b", recvNanos: 3_000_000)
        decode(coord, requestId: "a", recvNanos: 5_000_000)

        let reqs = records(log, segment: PopulationSegment.request)
        XCTAssertEqual(reqs.map(\.fetchSeq), [2, 1])
        XCTAssertEqual(reqs.map(\.flow), ["item_refetch", "cold_start"])
        XCTAssertEqual(reqs.map(\.durationMs), [1.0, 4.0])
    }

    func testApplyContextSkipsBoardsThatWereNeverApplied() {
        let (coord, _) = makeCoordinator(Clock())
        coord.fetchIssued(productId: "boss", flow: .coldStart, requestId: "a")
        coord.fetchIssued(productId: "boss", flow: .itemRefetch, requestId: "b")
        decode(coord, requestId: "a", recvNanos: 1)
        decode(coord, requestId: "b", recvNanos: 2)

        XCTAssertEqual(coord.takeContextForApply(productId: "boss", requestId: "b").seq, 2)
        XCTAssertEqual(coord.takeContextForApply(productId: "boss", requestId: "a").flow, .unknown)
    }

    // MARK: - Fetches that never produce a full board

    func testCountsOnlyReplyDoesNotShiftTheNextBoard() throws {
        try assertNextBoardIsTimedFromItsOwnSend(afterReply: { id in
            ["request_id": id, "payload": ["type": "work_tree_update", "update": [
                "product_id": "boss", "base_sequence": 1, "sequence": 2, "changes": [String: Any](),
            ] as [String: Any]]]
        })
    }

    func testRepositoryHistoryReplyDoesNotShiftTheNextBoard() throws {
        try assertNextBoardIsTimedFromItsOwnSend(repositoryHistory: true, afterReply: { id in
            ["request_id": id, "payload": self.boardPayload()]
        })
    }

    func testFailedRequestDoesNotShiftTheNextBoard() throws {
        try assertNextBoardIsTimedFromItsOwnSend(afterReply: { id in
            ["request_id": id, "payload": ["type": "work_error", "message": "board unavailable"]]
        })
    }

    func testDroppedConnectionDoesNotShiftTheNextBoard() throws {
        let directory = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        let path = "\(directory)/pop-\(UUID().uuidString.prefix(8)).sock"
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let age = Clock()
        let log = PopulationTimingLog(directory: nil)
        let timing = PopulationTiming(log: log, nowNanos: {
            let now = PopulationTiming.now()
            return now > age.nanos ? now - age.nanos : 0
        })
        let client = EngineClient(socketPath: path, populationTiming: timing)
        client.start()
        defer { client.stop() }

        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil { client.isReachable })
        age.nanos = 5_000_000_000
        let lost = client.sendGetWorkTree(productId: "boss", flow: .coldStart)
        XCTAssertNotNil(first.readLine(timeout: 5))
        first.close()

        // The reconnect follows the dropped connection's teardown.
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil { client.isReachable })
        age.nanos = 0
        let next = client.sendGetWorkTree(productId: "boss", flow: .reconnect)
        XCTAssertNotNil(second.readLine(timeout: 5))
        // A reply to the lost id no longer matches anything.
        for id in [lost, next] {
            var line = try JSONSerialization.data(
                withJSONObject: ["request_id": id, "payload": boardPayload()])
            line.append(0x0A)
            second.sendBytes(line)
        }

        XCTAssertTrue(waitUntil { self.records(log, segment: PopulationSegment.decode).count == 2 })
        let reqs = records(log, segment: PopulationSegment.request)
        XCTAssertEqual(reqs.map(\.fetchSeq), [2])
        XCTAssertEqual(reqs.map(\.flow), ["reconnect"])
        XCTAssertLessThan(try XCTUnwrap(reqs.first).durationMs, 5_000)
    }

    /// Sends a fetch dated 5 s in the past, answers it with `afterReply`,
    /// then checks the next full board is timed from its own send.
    private func assertNextBoardIsTimedFromItsOwnSend(
        repositoryHistory: Bool = false,
        afterReply: (String) -> [String: Any]
    ) throws {
        let age = Clock()
        let log = PopulationTimingLog(directory: nil)
        let timing = PopulationTiming(log: log, nowNanos: {
            let now = PopulationTiming.now()
            return now > age.nanos ? now - age.nanos : 0
        })
        let client = EngineClient(socketPath: "/unused", populationTiming: timing)
        client.simulateConnectedForTesting = true
        func consume(_ envelope: [String: Any]) throws {
            let data = try JSONSerialization.data(withJSONObject: envelope)
            client.consumeLineForTesting(String(decoding: data, as: UTF8.self))
        }

        // A counts-only update needs a full snapshot to apply on top of.
        let base = client.sendGetWorkTree(productId: "boss", flow: .coldStart)
        try consume(["request_id": base, "payload": ["type": "work_tree_update", "update": [
            "product_id": "boss", "sequence": 1, "changes": boardPayload(),
        ] as [String: Any]]])

        age.nanos = 5_000_000_000
        let stale = client.sendGetWorkTree(
            productId: "boss", flow: .itemRefetch, repositoryHistory: repositoryHistory)
        try consume(afterReply(stale))

        age.nanos = 0
        let next = client.sendGetWorkTree(productId: "boss", flow: .productSwitch)
        try consume(["request_id": next, "payload": boardPayload()])

        let request = try XCTUnwrap(records(log, segment: PopulationSegment.request).last)
        XCTAssertEqual(request.fetchSeq, 3)
        XCTAssertEqual(request.flow, "product_switch")
        XCTAssertLessThan(request.durationMs, 5_000)
        XCTAssertEqual(records(log, segment: PopulationSegment.request).count, 2)
    }

    private func boardPayload() -> [String: Any] {
        ["type": "work_tree", "product": [
            "id": "boss", "name": "Boss", "slug": "boss", "description": "",
            "status": "active", "created_at": "", "updated_at": "",
        ]]
    }

    private func decode(_ coord: PopulationTiming, requestId: String, recvNanos: UInt64) {
        coord.workTreeDecoded(
            productId: "boss", requestId: requestId, lineRecvNanos: recvNanos, decodeEndNanos: recvNanos,
            payloadBytes: 1, projects: 0, tasks: 0, revisions: 0, chores: 0,
            taskRuntimes: 0, dependencies: 0
        )
    }

    private func waitUntil(_ predicate: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(5)
        while Date() < deadline {
            if predicate() { return true }
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        return predicate()
    }

    // MARK: - apply + render segments

    func testRecordApplyLogsTotalAndSubSteps() throws {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)
        let ctx = PopulationFetchContext(
            flow: .productSwitch, productId: "boss", seq: 1, productFetchCount: 1, items: 1_908
        )
        coord.recordApply(
            context: ctx,
            applyStartNanos: 0,
            bucketStartNanos: 1_000_000,       // bucket rebuild: 1ms → 4ms = 3ms
            bucketEndNanos: 4_000_000,
            sortEndNanos: 6_000_000,           // sort: 4ms → 6ms = 2ms
            applyEndNanos: 10_000_000          // total: 0 → 10ms
        )
        XCTAssertEqual(
            try XCTUnwrap(records(log, segment: PopulationSegment.applyBucketRebuild).first).durationMs,
            3.0, accuracy: 0.0001
        )
        XCTAssertEqual(
            try XCTUnwrap(records(log, segment: PopulationSegment.applySort).first).durationMs,
            2.0, accuracy: 0.0001
        )
        let total = try XCTUnwrap(records(log, segment: PopulationSegment.apply).first)
        XCTAssertEqual(total.durationMs, 10.0, accuracy: 0.0001)
        XCTAssertEqual(total.items, 1_908)
        XCTAssertEqual(total.flow, "product_switch")
    }

    func testRecordRenderAndSubstepColumn() throws {
        let clock = Clock()
        let (coord, log) = makeCoordinator(clock)
        let ctx = PopulationFetchContext(
            flow: .coldStart, productId: "boss", seq: 1, productFetchCount: 1, items: 400
        )
        coord.recordRenderSubstep(
            context: ctx,
            segment: PopulationSegment.renderColumnBuild,
            startNanos: 0, endNanos: 2_500_000, column: "done"
        )
        coord.recordRender(context: ctx, startNanos: 0, endNanos: 8_000_000)

        let col = try XCTUnwrap(records(log, segment: PopulationSegment.renderColumnBuild).first)
        XCTAssertEqual(col.durationMs, 2.5, accuracy: 0.0001)
        XCTAssertEqual(col.column, "done")
        XCTAssertEqual(
            try XCTUnwrap(records(log, segment: PopulationSegment.render).first).durationMs,
            8.0, accuracy: 0.0001
        )
    }

    // MARK: - Helpers

    private func makeRecord(tsEpochMs: Int64, productId: String) -> PopulationTimingRecord {
        PopulationTimingRecord(
            tsEpochMs: tsEpochMs,
            flow: PopulationFlow.coldStart.rawValue,
            productId: productId,
            segment: PopulationSegment.request,
            durationMs: 1.0
        )
    }
}
