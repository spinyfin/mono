import XCTest
import os
@testable import Boss

/// Regression guards for UI performance design entry 7: `EngineClient.emit`
/// accumulate-and-drain. A burst of N enqueued events must become one
/// main-actor drain turn delivering them in FIFO order, with
/// `UIUpdateCounters.recordEngineEventMainActor` counting on delivery
/// (not enqueue).
final class EngineClientEventBatchingTests: XCTestCase {
    func testLargeDrainYieldsToInputWithoutDroppingOrReorderingEvents() {
        let client = EngineClient(socketPath: "/tmp/boss-event-fairness-\(UUID().uuidString).sock")
        let delivered = OSAllocatedUnfairLock(initialState: [String]())
        let all = expectation(description: "all events delivered")
        let input = expectation(description: "input gets a turn during the drain")
        client.onEvent = { event in
            guard case .error(let message, _) = event else { return }
            let count = delivered.withLock { rows in rows.append(message); return rows.count }
            if count == 1 {
                DispatchQueue.main.async {
                    XCTAssertLessThan(delivered.withLock { $0.count }, 1000)
                    input.fulfill()
                }
            }
            if count == 1000 { all.fulfill() }
        }
        for index in 0..<1000 { client.emitForTesting(.error(message: String(index))) }
        wait(for: [input, all], timeout: 5)
        XCTAssertEqual(delivered.withLock { $0 }, (0..<1000).map(String.init))
    }

    func testMissingLiveWorkerSnapshotDoesNotPublishState() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-missing-\(UUID().uuidString).sock")
        let delivered = expectation(description: "decode error delivered")
        client.onEvent = { event in
            guard case .error(let message, _) = event else {
                XCTFail("missing snapshot must not publish worker state")
                return
            }
            XCTAssertEqual(message, "worker_live_states_list missing states")
            delivered.fulfill()
        }

        client.consumeLineForTesting("""
        {"payload":{"type":"worker_live_states_list"}}
        """)

        wait(for: [delivered], timeout: 2)
    }

    func testMalformedLiveWorkerSnapshotDoesNotPublishPartialState() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-malformed-\(UUID().uuidString).sock")
        let delivered = expectation(description: "decode error delivered")
        client.onEvent = { event in
            guard case .error(let message, _) = event else {
                XCTFail("malformed snapshot must not publish worker state")
                return
            }
            XCTAssertEqual(message, "worker_live_states_list contains invalid state")
            delivered.fulfill()
        }

        client.consumeLineForTesting("""
        {"payload":{"type":"worker_live_states_list","states":[{"slot_id":1,"run_id":"run-1","model":"model","activity":"working"},{"slot_id":2,"run_id":"run-2","model":"model","activity":"future_activity"}]}}
        """)

        wait(for: [delivered], timeout: 2)
    }

    func testDuplicateLiveWorkerRunIdDoesNotPublishState() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-dup-run-\(UUID().uuidString).sock")
        let delivered = expectation(description: "duplicate run_id decode error delivered")
        client.onEvent = { event in
            guard case .error(let message, _) = event else {
                XCTFail("duplicate run_id snapshot must not publish worker state")
                return
            }
            XCTAssertEqual(message, "worker_live_states_list contains duplicate ids")
            delivered.fulfill()
        }

        client.consumeLineForTesting("""
        {"payload":{"type":"worker_live_states_list","states":[{"slot_id":1,"run_id":"run-1","model":"model","activity":"working"},{"slot_id":2,"run_id":"run-1","model":"model","activity":"idle"}]}}
        """)

        wait(for: [delivered], timeout: 2)
    }

    func testDuplicateLiveWorkerSlotIdDoesNotPublishState() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-dup-slot-\(UUID().uuidString).sock")
        let delivered = expectation(description: "duplicate slot_id decode error delivered")
        client.onEvent = { event in
            guard case .error(let message, _) = event else {
                XCTFail("duplicate slot_id snapshot must not publish worker state")
                return
            }
            XCTAssertEqual(message, "worker_live_states_list contains duplicate ids")
            delivered.fulfill()
        }

        client.consumeLineForTesting("""
        {"payload":{"type":"worker_live_states_list","states":[{"slot_id":1,"run_id":"run-1","model":"model","activity":"working"},{"slot_id":1,"run_id":"run-2","model":"model","activity":"idle"}]}}
        """)

        wait(for: [delivered], timeout: 2)
    }

    func testBurstDeliversInOrderOnSingleDrainTurn() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-\(UUID().uuidString).sock")
        let n = 50
        let delivered = OSAllocatedUnfairLock(initialState: [String]())
        let exp = expectation(description: "all events delivered")
        exp.expectedFulfillmentCount = n

        client.onEvent = { event in
            if case .error(let message, _) = event {
                delivered.withLock { $0.append(message) }
                exp.fulfill()
            }
        }

        // Synchronous burst before the main-actor drain can run — the
        // whole batch must collapse into one scheduled drain turn.
        for i in 0..<n {
            client.emitForTesting(.error(message: "\(i)"))
        }

        wait(for: [exp], timeout: 2)
        waitForDrainTurns(client, atLeast: 1)

        let messages = delivered.withLock { $0 }
        XCTAssertEqual(messages, (0..<n).map(String.init), "events must deliver in enqueue order")
        XCTAssertEqual(
            client.completedDrainTurnsForTesting(),
            1,
            "a synchronous burst must complete as a single main-actor drain turn"
        )
    }

    func testCounterRecordsOncePerDeliveredEvent() {
        // Use the process-wide shared counter; tests in a shard are
        // sequential, so a before/after delta equals this burst size.
        let before = UIUpdateCounters.shared.currentCounts().engineEventsMainActor

        let client = EngineClient(socketPath: "/tmp/boss-event-batch-counter-\(UUID().uuidString).sock")
        let n = 20
        let exp = expectation(description: "burst delivered")
        exp.expectedFulfillmentCount = n
        client.onEvent = { _ in exp.fulfill() }

        for i in 0..<n {
            client.emitForTesting(.error(message: "e\(i)"))
        }

        wait(for: [exp], timeout: 2)
        waitForDrainTurns(client, atLeast: 1)

        let after = UIUpdateCounters.shared.currentCounts().engineEventsMainActor
        XCTAssertEqual(
            after - before,
            UInt64(n),
            "recordEngineEventMainActor must fire once per delivered event"
        )
    }

    func testSecondBurstAfterDrainSchedulesNewTurn() {
        let client = EngineClient(socketPath: "/tmp/boss-event-batch-second-\(UUID().uuidString).sock")
        let first = expectation(description: "first event")
        let second = expectation(description: "second event")
        let count = OSAllocatedUnfairLock(initialState: 0)

        client.onEvent = { _ in
            let n = count.withLock { state -> Int in
                state += 1
                return state
            }
            if n == 1 { first.fulfill() }
            if n == 2 { second.fulfill() }
        }

        client.emitForTesting(.error(message: "a"))
        wait(for: [first], timeout: 2)
        waitForDrainTurns(client, atLeast: 1)
        XCTAssertEqual(client.completedDrainTurnsForTesting(), 1)

        client.emitForTesting(.error(message: "b"))
        wait(for: [second], timeout: 2)
        waitForDrainTurns(client, atLeast: 2)
        XCTAssertEqual(
            client.completedDrainTurnsForTesting(),
            2,
            "a later emit after the queue has drained must schedule a new turn"
        )
    }

    /// `onEvent` fulfills during the drain; the drain turn counter only
    /// advances after the empty-queue exit. Spin the run loop briefly so
    /// the main-actor task can finish before we assert on the counter.
    private func waitForDrainTurns(_ client: EngineClient, atLeast: UInt64) {
        let deadline = Date().addingTimeInterval(2)
        while client.completedDrainTurnsForTesting() < atLeast {
            if Date() > deadline {
                XCTFail("timed out waiting for completedDrainTurns >= \(atLeast)")
                return
            }
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
    }
}
