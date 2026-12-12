import XCTest
@testable import Boss

@MainActor
final class WorkerLiveDeltaTests: XCTestCase {
    private func worker(_ id: String, _ slot: Int, _ activity: String = "working") -> [String: Any] {
        ["run_id": id, "slot_id": slot, "model": "test", "activity": activity]
    }

    private func feed(_ client: EngineClient, _ payload: [String: Any]) throws {
        let data = try JSONSerialization.data(withJSONObject: ["payload": payload])
        client.consumeLineForTesting(String(decoding: data, as: UTF8.self))
    }

    func testOnlyANewConnectionClearsTheBase() {
        let client = EngineClient(socketPath: "/tmp/worker-generation-\(UUID().uuidString).sock")
        var cache = WorkerLiveDeltaCache()
        cache.startConnection(1)
        cache.snapshot(sequence: 1, states: [], sections: [:], dispatch: [:])
        cache.startConnection(1)
        let update: [String: Any] = ["sequence": UInt64(2), "base_sequence": UInt64(1), "upserts": [], "removals": []]
        XCTAssertNotNil(cache.apply(update, parse: client.parseWorkerLiveState))
        cache.startConnection(2)
        XCTAssertNil(cache.apply(update, parse: client.parseWorkerLiveState))
        XCTAssertTrue(cache.requestResync())
        XCTAssertFalse(cache.requestResync())
    }

    func testDeltasAndFullSnapshotProduceTheSameViewModel() async throws {
        let model = ChatViewModel(socketPath: "/tmp/worker-delta-\(UUID().uuidString).sock")
        let expected = ChatViewModel(socketPath: "/tmp/worker-full-\(UUID().uuidString).sock")
        let delivered = expectation(description: "snapshot and deltas")
        delivered.expectedFulfillmentCount = 3
        model.engine.onEvent = { event in
            model.applyEventForTest(event)
            delivered.fulfill()
        }
        try feed(model.engine, ["type": "worker_live_states_list", "sequence": 1,
                                "states": [worker("a", 1), worker("b", 2)],
                                "doing_sections": ["card": "coding"]])
        try feed(model.engine, ["type": "worker_live_states_delta", "update": [
            "sequence": 2, "base_sequence": 1, "upserts": [worker("a", 1, "idle"), worker("c", 3)],
            "removals": ["b"], "doing_sections": ["card": "reviewing"]]])
        try feed(model.engine, ["type": "worker_live_states_delta", "update": [
            "sequence": 3, "base_sequence": 2, "upserts": [worker("c", 3, "idle")], "removals": ["a"],
            "doing_sections": [:], "queued_dispatch": [:]]])
        await fulfillment(of: [delivered], timeout: 3)
        expected.applyEventForTest(.workerLiveStatesList(states: [try XCTUnwrap(expected.engine.parseWorkerLiveState(worker("c", 3, "idle")))]))
        XCTAssertEqual(model.liveWorkerStates.bySlot, expected.liveWorkerStates.bySlot)
        XCTAssertEqual(model.liveWorkerStates.byRunID, expected.liveWorkerStates.byRunID)
        XCTAssertEqual(model.doingSectionsByID, expected.doingSectionsByID)
        XCTAssertEqual(model.queuedDispatchByID, expected.queuedDispatchByID)
    }

    func testGapRequestsOneResyncAndSnapshotRestoresDeltaProcessing() async throws {
        let client = EngineClient(socketPath: "/tmp/worker-gap-\(UUID().uuidString).sock")
        client.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        client.outboundRecorder = { requests.append($0) }
        let delivered = expectation(description: "only valid state events")
        delivered.expectedFulfillmentCount = 3
        var states: [[WorkerLiveState]] = []
        client.onEvent = { event in
            guard case .workerLiveStatesList(let values, _, _, _) = event else { return }
            states.append(values)
            delivered.fulfill()
        }
        try feed(client, ["type": "worker_live_states_list", "sequence": 1, "states": [worker("a", 1)]])
        let gap: [String: Any] = ["type": "worker_live_states_delta", "update": [
            "sequence": 4, "base_sequence": 3, "upserts": [], "removals": ["a"]]]
        try feed(client, gap)
        try feed(client, gap)
        try feed(client, ["type": "worker_live_states_list", "sequence": 5, "states": [worker("b", 2)]])
        try feed(client, ["type": "worker_live_states_delta", "update": [
            "sequence": 6, "base_sequence": 5, "upserts": [], "removals": ["b"]]])
        await fulfillment(of: [delivered], timeout: 3)
        XCTAssertEqual(requests.filter { $0["type"] as? String == "list_worker_live_states" }.count, 1)
        XCTAssertEqual(states.map { $0.map(\.runId) }, [["a"], ["b"], []])
    }
}
