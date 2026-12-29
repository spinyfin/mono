import Darwin
import XCTest
import os
@testable import Boss

/// Drives a real `EngineClient` over a Unix socket with one decode blocked,
/// asserting that lifecycle events (`.disconnected`, `.connected`) are
/// delivered behind the replies already handed to the decoder.
final class EngineClientLifecycleOrderingTests: XCTestCase {
    func testEngineClientSendsAndReceivesTheCompleteEightWaySplit() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let connected = expectation(description: "connected")
        let received = expectation(description: "split replies")
        received.expectedFulfillmentCount = 5
        let values = OSAllocatedUnfairLock(initialState: [DriverTrafficSplit]())
        client.onEvent = { event in
            switch event {
            case .connected: connected.fulfill()
            case .driverTrafficSplitResult(let split, _, _, _):
                values.withLock { $0.append(split) }
                received.fulfill()
            default: break
            }
        }
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        wait(for: [connected], timeout: 5)
        let split = DriverTrafficSplit(
            grok: 10, claude: 15, codex: 30, agy: 15, agy3p: 10, kiro: 10, bedrock: 5, openrouter: 5)
        client.sendSetDriverTrafficSplit(split)
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
        XCTAssertEqual(payload["type"] as? String, "set_driver_traffic_split")
        let sent = try XCTUnwrap(payload["split"] as? [String: Any])
        for (driver, share) in [
            "grok": 10, "claude": 15, "codex": 30, "agy": 15, "agy-3p": 10, "kiro": 10, "bedrock": 5, "openrouter": 5,
        ] {
            XCTAssertEqual(sent[driver] as? Int, share)
        }
        XCTAssertNil(sent["launch_enabled"])
        let replies: [[String: Any]] = [
            sent,
            ["grok": 10, "claude": 20, "codex": 30, "agy": 40],
            ["grok": 10, "claude": 60, "codex": 30],
            ["grok": 0, "claude": 100, "codex": 0, "agy": 1],
            ["grok": 0, "claude": 101, "codex": 0, "agy": -1],
        ]
        for raw in replies {
            var data = try JSONSerialization.data(withJSONObject: [
                "payload": ["type": "driver_traffic_split_result", "split": raw],
            ])
            data.append(0x0A)
            peer.sendBytes(data)
        }
        wait(for: [received], timeout: 5)
        let legacy = DriverTrafficSplit(grok: 10, claude: 20, codex: 30, agy: 40)
        XCTAssertEqual(values.withLock { $0 }, [split, legacy, .engineDefault, .engineDefault, .engineDefault])
    }

    func testEngineClientDecodesEffectiveRoutingBesideConfiguredSplit() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let connected = expectation(description: "connected")
        let received = expectation(description: "split replies")
        received.expectedFulfillmentCount = 2
        let values = OSAllocatedUnfairLock(initialState: [(DriverTrafficSplit, DriverEffectiveRouting)]())
        client.onEvent = { event in
            switch event {
            case .connected: connected.fulfill()
            case .driverTrafficSplitResult(let split, let routing, _, _):
                values.withLock { $0.append((split, routing)) }
                received.fulfill()
            default: break
            }
        }
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        wait(for: [connected], timeout: 5)
        let replies: [[String: Any]] = [
            [
                "type": "driver_traffic_split_result",
                "split": ["grok": 0, "claude": 50, "codex": 0, "agy": 50],
            ],
            [
                "type": "driver_traffic_split_result",
                "split": ["grok": 0, "claude": 50, "codex": 0, "agy": 50],
                "effective": ["grok": 0, "claude": 100, "codex": 0, "agy": 0],
                "exclusions": ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"],
                "all_unavailable": false,
            ],
        ]
        for payload in replies {
            var data = try JSONSerialization.data(withJSONObject: ["payload": payload])
            data.append(0x0A)
            peer.sendBytes(data)
        }
        wait(for: [received], timeout: 5)
        let decoded = values.withLock { $0 }
        XCTAssertEqual(decoded.count, 2)
        let configured = DriverTrafficSplit(grok: 0, claude: 50, codex: 0, agy: 50)
        XCTAssertEqual(decoded[0].0, configured)
        XCTAssertEqual(decoded[0].1, .empty)
        XCTAssertEqual(decoded[1].0, configured)
        XCTAssertEqual(decoded[1].1.effective, DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0))
        XCTAssertEqual(decoded[1].1.exclusions, ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"])
        XCTAssertFalse(decoded[1].1.allUnavailable)
    }

    func testEngineClientSendsAndReceivesReviewDrivers() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let connected = expectation(description: "connected")
        let received = expectation(description: "review drivers replies")
        received.expectedFulfillmentCount = 2
        let values = OSAllocatedUnfairLock(initialState: [(ReviewDrivers, [String])]())
        client.onEvent = { event in
            switch event {
            case .connected: connected.fulfill()
            case .reviewDriversResult(let current, let eligible):
                values.withLock { $0.append((current, eligible)) }
                received.fulfill()
            default: break
            }
        }
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        wait(for: [connected], timeout: 5)

        client.sendGetReviewDrivers()
        let getEnvelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        let getPayload = try XCTUnwrap(getEnvelope["payload"] as? [String: Any])
        XCTAssertEqual(getPayload["type"] as? String, "get_review_drivers")

        let updated = ReviewDrivers(first: "claude", second: "agy")
        client.sendSetReviewDrivers(updated)
        let setEnvelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        let setPayload = try XCTUnwrap(setEnvelope["payload"] as? [String: Any])
        XCTAssertEqual(setPayload["type"] as? String, "set_review_drivers")
        let sentDrivers = (setPayload["drivers"] as? [String: Any])?["drivers"] as? [String]
        XCTAssertEqual(sentDrivers, ["claude", "agy"])

        let replies: [[String: Any]] = [
            [
                "type": "review_drivers_result",
                "current": ["drivers": ["claude", "agy"]],
                "eligible": ["agy", "claude", "codex"],
            ],
            [
                "type": "review_drivers_result",
                "current": ["drivers": ["claude", "claude"]],
                "eligible": ["agy", "claude", "codex"],
            ],
            [
                "type": "review_drivers_result",
                "current": ["drivers": ["codex", "agy"]],
                "eligible": ["agy", "claude", "codex"],
            ],
        ]
        for payload in replies {
            var data = try JSONSerialization.data(withJSONObject: ["payload": payload])
            data.append(0x0A)
            peer.sendBytes(data)
        }
        wait(for: [received], timeout: 5)
        let decoded = values.withLock { $0 }
        XCTAssertEqual(decoded.count, 2)
        XCTAssertEqual(decoded[0].0, updated)
        XCTAssertEqual(decoded[0].1, ["agy", "claude", "codex"])
        // Malformed duplicate pair is ignored; the next valid payload lands.
        XCTAssertEqual(decoded[1].0, ReviewDrivers(first: "codex", second: "agy"))
        XCTAssertEqual(decoded[1].1, ["agy", "claude", "codex"])
    }

    func testSetReviewDriversIsRetainedWhileDisconnected() {
        let client = EngineClient(socketPath: "/nonexistent/boss-review-drivers-retain.sock")
        XCTAssertNotNil(client.sendSetReviewDrivers(ReviewDrivers(first: "claude", second: "agy")))
        XCTAssertEqual(client.unsentActionCountForTesting, 1)
        XCTAssertEqual(client.unsentPayloadsForTesting.first?["type"] as? String, "set_review_drivers")
        let retainedDrivers = (client.unsentPayloadsForTesting.first?["drivers"] as? [String: Any])?["drivers"] as? [String]
        XCTAssertEqual(retainedDrivers, ["claude", "agy"])
        XCTAssertTrue(EngineClient.isRetainable([
            "type": "set_review_drivers",
            "drivers": ["drivers": ["claude", "agy"]],
        ]))
    }

    func testSetReviewDriversUnansweredWriteIsReportedUncertainAndNotReplayed() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        client.start()
        defer { client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        let id = try XCTUnwrap(client.sendSetReviewDrivers(ReviewDrivers(first: "claude", second: "agy")))
        XCTAssertNotNil(first.readLine(timeout: 5))
        XCTAssertEqual(client.awaitingReplyCountForTesting, 1)
        first.close()
        XCTAssertTrue(waitUntil(5) { client.uncertainActionsForTesting[id] == "set_review_drivers" })
        XCTAssertFalse(client.hasUnsentActions, "a written set_review_drivers is never auto-retained for replay")
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertNil(second.readLine(timeout: 0.3), "an uncertain set_review_drivers is not replayed")
    }

    func testAcceptedQueuedWritesReserveCapacityAcrossDisconnect() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let entered = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let rejected = OSAllocatedUnfairLock(initialState: 0)
        client.onEvent = { event in
            if case .actionNotSaved = event { rejected.withLock { $0 += 1 } }
        }
        client.start()
        defer { release.signal(); client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        // `isReachable` flips before the connection writes its capabilities.
        // Drain that registration so the hook only intercepts the attempted write.
        XCTAssertNotNil(first.readLine(timeout: 5, includingRegistration: true))
        client.setBeforeWriteHookForTesting { _, _ in
            entered.signal()
            _ = release.wait(timeout: .now() + 10)
        }
        client.sendLine(["type": "create_chore", "name": "attempted"])
        XCTAssertEqual(entered.wait(timeout: .now() + 5), .success)
        // Teardown is ordered ahead of these writes, but the caller still sees ready.
        client.stop()
        for index in 0..<EngineClient.maxUnsentActions {
            XCTAssertNotNil(client.sendLine(["type": "create_chore", "name": "reserved-\(index)"]))
        }
        XCTAssertNil(client.sendLine(["type": "create_chore", "name": "rejected"]))
        client.setBeforeWriteHookForTesting(nil)
        release.signal()
        XCTAssertTrue(waitUntil(5) { client.unsentActionCountForTesting == EngineClient.maxUnsentActions })
        XCTAssertTrue(waitUntil(5) { rejected.withLock { $0 == 1 } })
        first.close()
        client.start()
        let second = try XCTUnwrap(server.accept(timeout: 5))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        var names: Set<String> = []
        for _ in 0..<EngineClient.maxUnsentActions {
            let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(second.readLine(timeout: 5))) as? [String: Any])
            let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
            names.insert(try XCTUnwrap(payload["name"] as? String))
        }
        XCTAssertEqual(names, Set((0..<EngineClient.maxUnsentActions).map { "reserved-\($0)" }))
        XCTAssertNil(second.readLine(timeout: 0.2))
    }

    /// A revision filed while disconnected is retained and resent under a fresh
    /// request id; its refusal must still be attributed to the parent card.
    func testRetriedCreateRevisionRefusalIsAttributedToItsParent() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let refusals = OSAllocatedUnfairLock(initialState: [(message: String, parent: String)]())
        let plainErrors = OSAllocatedUnfairLock(initialState: 0)
        client.onEvent = { event in
            switch event {
            case .revisionRefused(let message, let parent): refusals.withLock { $0.append((message, parent)) }
            case .workError: plainErrors.withLock { $0 += 1 }
            default: break
            }
        }
        // Filed before any connection exists: retained for Retry, no request id.
        XCTAssertNil(client.sendCreateRevision(parentTaskId: "task_parent", description: "tighten it"))
        XCTAssertEqual(client.unsentActionCountForTesting, 1)
        client.start()
        defer { client.stop() }
        let connection = try XCTUnwrap(server.accept(timeout: 5))
        defer { connection.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(connection.readLine(timeout: 5))) as? [String: Any])
        XCTAssertEqual((envelope["payload"] as? [String: Any])?["type"] as? String, "create_revision")
        let requestID = try XCTUnwrap(envelope["request_id"] as? String)
        var reply = try JSONSerialization.data(withJSONObject: [
            "request_id": requestID,
            "payload": ["type": "work_error", "message": "PR is closed"],
        ])
        reply.append(0x0A)
        connection.sendBytes(reply)
        XCTAssertTrue(waitUntil(5) { refusals.withLock { !$0.isEmpty } })
        XCTAssertEqual(refusals.withLock { $0.first?.parent }, "task_parent")
        XCTAssertEqual(refusals.withLock { $0.first?.message }, "PR is closed")
        XCTAssertEqual(plainErrors.withLock { $0 }, 0)
    }

    func testBufferedEngineRequestAfterSocketLossCannotEnterRetryBatch() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let started = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let answered = OSAllocatedUnfairLock(initialState: false)
        client.setDecodeHookForTesting { data in
            if String(decoding: data, as: UTF8.self).contains("engine_request") {
                started.signal()
                _ = release.wait(timeout: .now() + 10)
            }
        }
        client.onEvent = { event in
            if case .engineRequest(let id, _) = event {
                client.sendListHostedPanesResponse(requestId: id, panes: [])
                answered.withLock { $0 = true }
            }
        }
        client.start()
        defer { release.signal(); client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        var request = try JSONSerialization.data(withJSONObject: [
            "payload": ["type": "engine_request", "request_id": "old-rpc", "request": ["kind": "list_hosted_panes"]],
        ])
        request.append(0x0A)
        first.sendBytes(request)
        XCTAssertEqual(started.wait(timeout: .now() + 5), .success)
        first.close()
        XCTAssertTrue(waitUntil(5) { !client.isReachable })
        client.sendLine(["type": "create_chore", "name": "the-only-mutation"])
        client.sendLine(["type": "list_products"])
        release.signal()
        XCTAssertTrue(waitUntil(5) { answered.withLock { $0 } })
        XCTAssertEqual(client.unsentActionCountForTesting, 1)
        XCTAssertTrue(client.uncertainActionsForTesting.isEmpty)
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(second.readLine(timeout: 5))) as? [String: Any])
        XCTAssertEqual((envelope["payload"] as? [String: Any])?["type"] as? String, "create_chore")
        XCTAssertNil(second.readLine(timeout: 0.2))
    }

    @MainActor
    func testMixedSocketOutcomesKeepUncertaintyAfterRetryAcknowledgment() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let model = ChatViewModel(socketPath: path)
        let client = model.engine
        client.onEvent = { event in
            if case .connected = event { model.isConnected = true }
            else { model.applyEventForTest(event) }
        }
        client.start()
        defer { client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        let uncertainID = try XCTUnwrap(client.sendLine(["type": "update_work_item", "id": "task", "patch": [:]]))
        XCTAssertNotNil(first.readLine(timeout: 5))
        first.close()
        XCTAssertTrue(waitUntil(5) { !model.isConnected })
        client.sendLine(["type": "create_chore", "name": "queued"])
        XCTAssertTrue(waitUntil(2) { model.hasUnsentActions })
        XCTAssertTrue(model.disconnectedActionNotice?.contains("update work item") == true)
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        model.retryDisconnectedActions()
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(second.readLine(timeout: 5))) as? [String: Any])
        var reply = try JSONSerialization.data(withJSONObject: [
            "request_id": try XCTUnwrap(envelope["request_id"] as? String),
            "payload": ["type": "work_error", "message": "fixture refusal"],
        ])
        reply.append(0x0A)
        second.sendBytes(reply)
        XCTAssertTrue(waitUntil(5) { !model.retryingDisconnectedActions })
        XCTAssertTrue(model.disconnectedActionNotice?.contains("update work item") == true)
        model.dismissDisconnectedActions()
        XCTAssertTrue(model.disconnectedActionNotice?.contains("update work item") == true)
        XCTAssertEqual(client.uncertainActionsForTesting, [uncertainID: "update_work_item"])
    }

    @MainActor
    private func connectedModel(server: TestSocketServer, path: String) throws -> (ChatViewModel, TestSocketServer.Peer) {
        let model = ChatViewModel(socketPath: path)
        model.engine.onEvent = { event in
            if case .connected = event { model.isConnected = true }
            else { model.applyEventForTest(event) }
        }
        model.engine.start()
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        return (model, peer)
    }

    @MainActor
    func testAcknowledgeClearsUncertaintyAndSecondDropDoesNotRelistReportedActions() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let (model, first) = try connectedModel(server: server, path: path)
        let client = model.engine
        defer { client.stop() }
        client.sendLine(["type": "update_work_item", "id": "task", "patch": [:]])
        XCTAssertNotNil(first.readLine(timeout: 5))
        first.close()
        XCTAssertTrue(waitUntil(5) { model.uncertainActionNotice != nil })
        let second = try XCTUnwrap(server.accept(timeout: 10))
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        client.sendLine(["type": "create_chore", "name": "second"])
        XCTAssertNotNil(second.readLine(timeout: 5))
        second.close()
        XCTAssertTrue(waitUntil(5) { model.uncertainActionNotice?.contains("create chore") == true })
        let notice = try XCTUnwrap(model.uncertainActionNotice)
        XCTAssertEqual(notice.components(separatedBy: "update work item").count - 1, 1, "earlier id must not be re-listed")
        XCTAssertFalse(notice.contains("-"), "raw ids must not be shown")
        XCTAssertEqual(client.uncertainActionsForTesting.count, 2)

        model.acknowledgeUncertainActions()
        XCTAssertNil(model.uncertainActionNotice)
        XCTAssertNil(model.disconnectedActionNotice)
        XCTAssertTrue(client.uncertainActionsForTesting.isEmpty)
    }

    @MainActor
    func testReadOnlyEvaluationDroppedBeforeReplyIsNotUncertain() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let (model, first) = try connectedModel(server: server, path: path)
        let client = model.engine
        defer { client.stop() }
        client.sendEvaluateDispatchAdmission(workItemId: "task")
        XCTAssertNotNil(first.readLine(timeout: 5))
        first.close()
        XCTAssertTrue(waitUntil(5) { !model.isConnected })
        XCTAssertTrue(waitUntil(5) { client.awaitingReplyCountForTesting == 0 })
        XCTAssertTrue(client.uncertainActionsForTesting.isEmpty)
        XCTAssertNil(model.uncertainActionNotice)
    }

    func testSessionReplyWithoutDirectResponseDoesNotAwaitConfirmation() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        client.sendLine(["type": "engine_response", "request_id": "rpc", "response": ["kind": "pane_state"]])
        XCTAssertNotNil(peer.readLine(timeout: 5))
        client.sendLine(["type": "release_review_terminal", "lease_id": "closed-window"])
        XCTAssertNotNil(peer.readLine(timeout: 5))
        XCTAssertEqual(client.awaitingReplyCountForTesting, 0)
        peer.close()
        XCTAssertTrue(waitUntil(5) { !client.isReachable })
        XCTAssertTrue(client.uncertainActionsForTesting.isEmpty)
        XCTAssertFalse(client.hasUnsentActions)
    }

    @MainActor
    func testDisconnectedDragRetriesAdmissionThenExactlyOneMove() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let model = ChatViewModel(socketPath: path)
        let client = model.engine
        client.onEvent = { event in
            if case .connected = event { model.isConnected = true }
            else {
                if case .dispatchAdmissionEvaluated = event {
                    // Discard must not erase the already-started semantic retry.
                    model.dismissDisconnectedActions()
                    XCTAssertTrue(client.hasRetriedActions)
                }
                model.applyEventForTest(event)
            }
        }
        let task = WorkTask(id: "drag-task", productID: "product", projectID: nil, kind: "chore",
                            name: "Drag me", description: "", status: "todo", priority: "medium",
                            ordinal: nil, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: "", autostart: false)
        model.choresByProductID = ["product": [task]]
        model.applyEventForTest(.disconnected)
        XCTAssertTrue(model.attemptDrop(task.id, onColumn: .doing, group: nil))
        XCTAssertTrue(waitUntil(2) { model.hasUnsentActions })
        XCTAssertNotNil(model.pendingDragAdmissionCheck)
        model.applyEventForTest(.error(message: "unrelated while parked"))
        XCTAssertNotNil(model.pendingDragAdmissionCheck)
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        model.retryDisconnectedActions()
        let admission = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        XCTAssertEqual((admission["payload"] as? [String: Any])?["type"] as? String, "evaluate_dispatch_admission")
        var unrelated = try JSONSerialization.data(withJSONObject: [
            "request_id": "unrelated",
            "payload": ["type": "error", "message": "unrelated after retry"],
        ])
        unrelated.append(0x0A)
        peer.sendBytes(unrelated)
        XCTAssertTrue(waitUntil(5) { model.workErrorMessage == "unrelated after retry" })
        XCTAssertNotNil(model.pendingDragAdmissionCheck)
        var reply = try JSONSerialization.data(withJSONObject: [
            "request_id": try XCTUnwrap(admission["request_id"] as? String),
            "payload": ["type": "dispatch_admission_evaluated", "admission": [
                "work_item_id": task.id, "would_dispatch": true,
                "pause": ["active": false, "overridable": false], "blockers": [],
            ]],
        ])
        reply.append(0x0A)
        peer.sendBytes(reply)
        XCTAssertTrue(waitUntil(5) { model.pendingDragAdmissionCheck == nil })
        XCTAssertTrue(model.retryingDisconnectedActions, "admission is not completion of the move")
        let move = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        XCTAssertEqual((move["payload"] as? [String: Any])?["type"] as? String, "move_work_item_on_board")
        XCTAssertNil(peer.readLine(timeout: 0.2), "exactly one move follows admission")
        var acknowledgment = try JSONSerialization.data(withJSONObject: [
            "request_id": try XCTUnwrap(move["request_id"] as? String),
            "payload": ["type": "work_error", "message": "fixture refusal"],
        ])
        acknowledgment.append(0x0A)
        peer.sendBytes(acknowledgment)
        XCTAssertTrue(waitUntil(5) { !model.retryingDisconnectedActions })
        XCTAssertNil(model.disconnectedActionNotice)
    }

    func testPeerClosesImmediatelyBeforeAttemptedMutationWrite() throws {
        for kind in ["create_chore", "update_work_item", "answer_operator_question"] {
            let path = socketPath()
            defer { unlink(path) }
            let server = try TestSocketServer(path: path)
            let client = EngineClient(socketPath: path)
            let entered = DispatchSemaphore(value: 0)
            let release = DispatchSemaphore(value: 0)
            let generation = OSAllocatedUnfairLock(initialState: 0)
            client.start()
            defer { release.signal(); client.stop() }
            let first = try XCTUnwrap(server.accept(timeout: 5))
            XCTAssertTrue(waitUntil(5) { client.isReachable })
            // `isReachable` flips before the connection writes its capabilities.
            // Drain that registration so the hook only intercepts the mutation.
            XCTAssertNotNil(first.readLine(timeout: 5, includingRegistration: true))
            client.setBeforeWriteHookForTesting { _, value in
                generation.withLock { $0 = value }
                entered.signal()
                _ = release.wait(timeout: .now() + 10)
            }
            let id = try XCTUnwrap(client.sendLine(["type": kind, "id": "example"]))
            XCTAssertEqual(entered.wait(timeout: .now() + 5), .success)
            XCTAssertTrue(client.isReachable, "the old connection must still appear live at submit")
            XCTAssertGreaterThan(generation.withLock { $0 }, 0)
            first.close()
            client.setBeforeWriteHookForTesting(nil)
            release.signal()
            XCTAssertTrue(waitUntil(5) { client.uncertainActionsForTesting[id] == kind })
            XCTAssertTrue(waitUntil(5) { client.failedWriteCompletionsForTesting == 1 }, "exercise the failed completion path")
            XCTAssertEqual(client.uncertainActionsForTesting, [id: kind])
            XCTAssertFalse(client.hasUnsentActions, "an attempted write cannot safely be replayed")
            let second = try XCTUnwrap(server.accept(timeout: 10))
            defer { second.close() }
            XCTAssertNil(second.readLine(timeout: 0.2))
        }
    }

    @MainActor
    func testRetriedAdmissionErrorSettlesParkedDragOnly() throws {
        try assertRetriedAdmissionReplySettlesParkedDrag(payload: ["type": "error", "message": "boom"])
    }

    @MainActor
    func testRetriedMalformedAdmissionReplySettlesParkedDragOnly() throws {
        try assertRetriedAdmissionReplySettlesParkedDrag(payload: ["type": "dispatch_admission_evaluated"])
    }

    @MainActor
    private func assertRetriedAdmissionReplySettlesParkedDrag(payload: [String: Any]) throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let model = ChatViewModel(socketPath: path)
        let client = model.engine
        // Parked while disconnected: the evaluate request sits in the unsent queue.
        let parked = ChatViewModel.PendingDragAdmissionCheck(taskID: "parked", column: .doing, group: nil)
        model.pendingDragAdmissionChecks["parked"] = parked
        model.pendingMoveOriginByTaskID["parked"] = .backlog
        model.optimisticColumnByTaskID["parked"] = .doing
        client.sendEvaluateDispatchAdmission(workItemId: "parked", requestId: parked.requestID)
        client.onEvent = { event in
            if case .connected = event { model.isConnected = true }
            else { model.applyEventForTest(event) }
        }
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        XCTAssertTrue(waitUntil(5) { model.isConnected })
        // A second drag whose request is unrelated and must survive. Added once
        // connected so the initial connection churn cannot settle it.
        let other = ChatViewModel.PendingDragAdmissionCheck(taskID: "other", column: .doing, group: nil)
        model.pendingDragAdmissionChecks["other"] = other
        model.pendingMoveOriginByTaskID["other"] = .backlog
        model.optimisticColumnByTaskID["other"] = .doing
        XCTAssertTrue(client.retryUnsentActions())
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        XCTAssertEqual(envelope["request_id"] as? String, parked.requestID, "Retry must reuse the original envelope id")
        var reply = try JSONSerialization.data(withJSONObject: ["request_id": parked.requestID, "payload": payload])
        reply.append(0x0A)
        peer.sendBytes(reply)
        XCTAssertTrue(waitUntil(5) { model.pendingDragAdmissionChecks["parked"] == nil })
        XCTAssertNil(model.optimisticColumnByTaskID["parked"])
        XCTAssertFalse(client.hasRetriedActions)
        XCTAssertNotNil(model.pendingDragAdmissionChecks["other"])
        XCTAssertEqual(model.optimisticColumnByTaskID["other"], .doing)
    }

    func testDisconnectedEditRetainsItsExactPatch() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        XCTAssertNil(client.sendUpdateWorkItem(id: "task", patch: ["description": "unsaved text"]))
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(peer.readLine(timeout: 5))) as? [String: Any])
        let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
        XCTAssertEqual(payload["type"] as? String, "update_work_item")
        XCTAssertEqual((payload["patch"] as? [String: String])?["description"], "unsaved text")
        XCTAssertNil(peer.readLine(timeout: 0.2))
    }

    func testActionDuringDisconnectIsRetriedExactlyOnce() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let connected = OSAllocatedUnfairLock(initialState: 0)
        let disconnected = OSAllocatedUnfairLock(initialState: false)
        let client = EngineClient(socketPath: path)
        client.onEvent = { event in
            if case .connected = event { connected.withLock { $0 += 1 } }
            if case .disconnected = event {
                XCTAssertNil(client.sendLine(["type": "create_chore", "name": "retained action"]))
                XCTAssertFalse(client.retryUnsentActions(), "retry during the gap keeps the action")
                disconnected.withLock { $0 = true }
            }
        }
        client.start()
        defer { client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { connected.withLock { $0 == 1 } })
        first.close()
        XCTAssertTrue(waitUntil(5) { disconnected.withLock { $0 } })
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { connected.withLock { $0 == 2 } })
        XCTAssertNil(second.readLine(timeout: 0.1), "mutations are not automatically replayed")
        XCTAssertTrue(client.retryUnsentActions())
        XCTAssertTrue(client.retryUnsentActions(), "a second click cannot resend the drained action")
        let data = try XCTUnwrap(second.readLine(timeout: 5))
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
        XCTAssertEqual(payload["type"] as? String, "create_chore")
        XCTAssertEqual(payload["name"] as? String, "retained action")
        XCTAssertNil(second.readLine(timeout: 0.2), "exactly one mutation reached the peer")
    }

    func testOnlyUserMutationsAreRetainedWhileDisconnected() {
        let client = EngineClient(socketPath: "/nonexistent/boss-retention.sock")
        // Replies to a dead session and reads must never enter the retry batch.
        XCTAssertNil(client.sendLine([
            "type": "engine_response", "request_id": "r1", "response": ["kind": "pane_state"],
        ]))
        XCTAssertNil(client.sendLine(["type": "get_work_tree", "product_id": "p"]))
        XCTAssertNil(client.sendLine(["type": "list_products"]))
        XCTAssertFalse(client.hasUnsentActions)
        XCTAssertEqual(client.unsentActionCountForTesting, 0)

        XCTAssertNil(client.sendLine(["type": "create_chore", "name": "kept"]))
        XCTAssertEqual(client.unsentActionCountForTesting, 1)
        for i in 0..<(EngineClient.maxUnsentActions + 10) {
            client.sendLine(["type": "create_chore", "name": "bulk-\(i)"])
        }
        XCTAssertEqual(client.unsentActionCountForTesting, EngineClient.maxUnsentActions, "buffer is capped")
        client.discardUnsentActions()
        XCTAssertFalse(client.hasUnsentActions)
    }

    func testRetryBatchContainsOnlyMutationsAfterNoiseWhileDisconnected() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        client.sendLine(["type": "engine_response", "request_id": "r1", "response": ["kind": "k"]])
        client.sendLine(["type": "get_work_tree", "product_id": "p"])
        client.sendLine(["type": "create_chore", "name": "real"])
        client.start()
        defer { client.stop() }
        let conn = try XCTUnwrap(server.accept(timeout: 5))
        defer { conn.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let data = try XCTUnwrap(conn.readLine(timeout: 5))
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let payload = try XCTUnwrap(envelope["payload"] as? [String: Any])
        XCTAssertEqual(payload["type"] as? String, "create_chore")
        XCTAssertNil(conn.readLine(timeout: 0.3), "nothing but the one mutation was replayed")
    }

    /// First-attempt send whose connection then dies without a reply: the
    /// outcome is surfaced as uncertain, not lost silently, and not replayed.
    func testUnansweredFirstAttemptIsReportedUncertainAndNotReplayed() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let client = makeClient(
            path: path, seen: seen, blocking: "never", started: DispatchSemaphore(value: 0),
            release: DispatchSemaphore(value: 0))
        client.start()
        defer { client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0 == [.connected] } })
        XCTAssertNotNil(client.sendLine(["type": "create_chore", "name": "in-flight"]))
        XCTAssertNotNil(first.readLine(timeout: 5))
        XCTAssertEqual(client.awaitingReplyCountForTesting, 1)
        first.close()  // no reply, connection lost
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.contains(.retryUncertain) } })
        XCTAssertEqual(client.awaitingReplyCountForTesting, 0)
        XCTAssertFalse(client.hasUnsentActions, "a written action is never auto-retained for replay")
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertNil(second.readLine(timeout: 0.3), "an uncertain action is not replayed")
    }

    /// A kind answered with a reply echoing `request_id` clears the in-flight
    /// record and confirms a retry; a retried action whose connection dies
    /// before any reply reports uncertainty.
    func testRetriedActionWithoutReplyReportsUncertainThenReplyConfirms() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let client = makeClient(
            path: path, seen: seen, blocking: "never", started: DispatchSemaphore(value: 0),
            release: DispatchSemaphore(value: 0))
        client.sendLine(["type": "create_chore", "name": "a"])
        client.start()
        defer { client.stop() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        XCTAssertNotNil(first.readLine(timeout: 5))
        first.close()
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.contains(.retryUncertain) } })

        // Same flow on a fresh connection, this time answered.
        client.sendLine(["type": "create_chore", "name": "b"])
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let data = try XCTUnwrap(second.readLine(timeout: 5))
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        var reply = try JSONSerialization.data(withJSONObject: [
            "request_id": try XCTUnwrap(envelope["request_id"] as? String),
            "payload": ["type": "error", "message": "ok"],
        ])
        reply.append(0x0A)
        second.sendBytes(reply)
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.contains(.retryConfirmed) } })
        XCTAssertEqual(client.awaitingReplyCountForTesting, 0)
    }

    private enum Seen: Equatable {
        case reply(String)
        case connected
        case disconnected
        case retryConfirmed
        case retryUncertain
    }

    private func line(_ message: String) throws -> Data {
        let envelope: [String: Any] = [
            "request_id": "test",
            "payload": ["type": "error", "message": message],
        ]
        var data = try JSONSerialization.data(withJSONObject: envelope, options: [])
        data.append(0x0A)
        return data
    }

    private func socketPath() -> String {
        let dir = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        return "\(dir)/boss-lifecycle-\(UUID().uuidString.prefix(8)).sock"
    }

    private func makeClient(
        path: String, seen: OSAllocatedUnfairLock<[Seen]>, blocking blockedMessage: String,
        started: DispatchSemaphore, release: DispatchSemaphore
    ) -> EngineClient {
        let client = EngineClient(socketPath: path)
        client.setDecodeHookForTesting { data in
            if String(decoding: data, as: UTF8.self).contains(blockedMessage) {
                started.signal()
                release.wait()
            }
        }
        client.onEvent = { event in
            switch event {
            case .connected: seen.withLock { $0.append(.connected) }
            case .disconnected: seen.withLock { $0.append(.disconnected) }
            case .error(let message, _): seen.withLock { $0.append(.reply(message)) }
            case .retriedActionsStatus(let message):
                seen.withLock { $0.append(message == nil ? .retryConfirmed : .retryUncertain) }
            default: break
            }
        }
        return client
    }

    private func waitUntil(_ timeout: TimeInterval, _ predicate: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if predicate() { return true }
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        return predicate()
    }

    /// Receive-EOF termination: old reply (decode blocked) → disconnected →
    /// reconnect's connected → new reply.
    func testEofDisconnectAndReconnectStayBehindBlockedDecode() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let started = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let client = makeClient(
            path: path, seen: seen, blocking: "old-reply", started: started, release: release)
        client.start()
        defer { client.stop() }

        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0 } == [.connected] })
        first.sendBytes(try line("old-reply"))
        XCTAssertEqual(started.wait(timeout: .now() + 5), .success)
        first.close()  // EOF while the old decode is blocked

        let second = try XCTUnwrap(server.accept(timeout: 10), "client reconnected")
        second.sendBytes(try line("new-reply"))
        // Neither lifecycle event may overtake the blocked old reply.
        RunLoop.current.run(until: Date().addingTimeInterval(0.5))
        XCTAssertEqual(seen.withLock { $0 }, [.connected])

        release.signal()
        let expected: [Seen] = [
            .connected, .reply("old-reply"), .disconnected, .connected, .reply("new-reply"),
        ]
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.count >= expected.count } })
        XCTAssertEqual(seen.withLock { $0 }, expected)
        second.close()
    }

    func testDelayedDisconnectDoesNotInvalidateRetryOnReplacementConnection() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let started = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let client = makeClient(
            path: path, seen: seen, blocking: "old-reply", started: started, release: release)
        XCTAssertNil(client.sendLine(["type": "create_product", "name": "pending"]))
        client.start()
        defer { client.stop() }
        defer { release.signal() }
        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0 == [.connected] } })
        first.sendBytes(try line("old-reply"))
        XCTAssertEqual(started.wait(timeout: .now() + 5), .success)
        first.close()
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        XCTAssertTrue(waitUntil(5) { client.isReachable })
        XCTAssertTrue(client.retryUnsentActions())
        let data = try XCTUnwrap(second.readLine(timeout: 5))
        let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let id = try XCTUnwrap(envelope["request_id"] as? String)
        var response = try JSONSerialization.data(withJSONObject: [
            "request_id": id, "payload": ["type": "error", "message": "new-reply"],
        ])
        response.append(0x0A)
        second.sendBytes(response)
        release.signal()
        let expected: [Seen] = [
            .connected, .reply("old-reply"), .disconnected, .connected, .retryConfirmed, .reply("new-reply"),
        ]
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.count >= expected.count } })
        XCTAssertEqual(seen.withLock { $0 }, expected)
    }

    func testDelayedMalformedFrameCannotCloseReplacementConnection() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let started = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let client = makeClient(
            path: path, seen: seen, blocking: "invalid-frame", started: started, release: release)
        client.start()
        defer { client.stop() }
        defer { release.signal() }

        let first = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0 } == [.connected] })
        first.sendBytes(Data("invalid-frame\n".utf8) + (try line("rejected-reply")))
        XCTAssertEqual(started.wait(timeout: .now() + 5), .success)
        first.close()
        let second = try XCTUnwrap(server.accept(timeout: 10))
        defer { second.close() }
        second.sendBytes(try line("new-reply"))
        release.signal()

        let expected: [Seen] = [.connected, .disconnected, .connected, .reply("new-reply")]
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.count >= expected.count } })
        XCTAssertEqual(seen.withLock { $0 }, expected)
        second.sendBytes(try line("still-connected"))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.contains(.reply("still-connected")) } })
        XCTAssertEqual(seen.withLock { $0 }, expected + [.reply("still-connected")])
    }

    /// State-callback termination (`cancel()` → `.cancelled`) while a decode
    /// is blocked: exactly one `.disconnected`, after the old reply.
    func testStateCallbackDisconnectStaysBehindBlockedDecode() throws {
        let path = socketPath()
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let seen = OSAllocatedUnfairLock(initialState: [Seen]())
        let started = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let client = makeClient(
            path: path, seen: seen, blocking: "old-reply", started: started, release: release)
        client.start()

        let conn = try XCTUnwrap(server.accept(timeout: 5))
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0 } == [.connected] })
        conn.sendBytes(try line("old-reply"))
        XCTAssertEqual(started.wait(timeout: .now() + 5), .success)
        client.stop()  // cancels the connection → .cancelled state callback

        RunLoop.current.run(until: Date().addingTimeInterval(0.5))
        XCTAssertEqual(seen.withLock { $0 }, [.connected], "disconnect held behind blocked decode")

        release.signal()
        XCTAssertTrue(waitUntil(5) { seen.withLock { $0.count >= 3 } })
        RunLoop.current.run(until: Date().addingTimeInterval(0.3))
        XCTAssertEqual(seen.withLock { $0 }, [.connected, .reply("old-reply"), .disconnected])
        conn.close()
    }
}
