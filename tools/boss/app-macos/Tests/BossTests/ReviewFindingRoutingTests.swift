import XCTest
@testable import Boss

@MainActor
final class ReviewFindingRoutingTests: XCTestCase {
    func testStatusRowRefreshesWhenRoutingActionsBecomeUnavailable() {
        var actionable = WorkBoardCardStatusRow(statuses: [])
        actionable.onRouteFindings = { _ in }
        let readOnly = WorkBoardCardStatusRow(statuses: [])
        XCTAssertNotEqual(actionable, readOnly)
    }

    func testWireRepliesDecodeAndKeepRequestCorrelation() async {
        let client = EngineClient(socketPath: "/tmp/review-routing-test.sock")
        let received = expectation(description: "typed routing replies")
        received.expectedFulfillmentCount = 3
        client.onEvent = { event in
            guard case .reviewFindingReply(let reply, let requestId) = event else {
                XCTFail("Expected a typed review reply")
                return
            }
            XCTAssertEqual(requestId, "request")
            XCTAssertEqual(reply.workItemId, "parent")
            switch reply {
            case .snapshot(let snapshot):
                XCTAssertTrue(snapshot.routingEnabled)
                XCTAssertEqual(snapshot.findings.first?.id, "finding")
            case .routed(let routed):
                XCTAssertEqual(routed.summary.destinations?.first?.action, .followUpAfterMerge)
                XCTAssertEqual(routed.summary.remainingCount, 0)
            case .rejected(_, let message): XCTAssertEqual(message, "The PR head changed.")
            }
            received.fulfill()
        }
        client.consumeLineForTesting("""
        {"request_id":"request","payload":{"type":"non_blocking_review_findings_result","work_item_id":"parent","verdict_id":"verdict","head_sha":"head","routing_enabled":true,"findings":[{"id":"finding","category":"coverage","confidence":"high","detail":"Cover reconnects.","file":"Connection.swift","severity":"low","title":"Reconnect coverage"}]}}
        """)
        client.consumeLineForTesting("""
        {"request_id":"request","payload":{"type":"non_blocking_review_findings_routed","work_item_id":"parent","verdict_id":"verdict","head_sha":"head","summary":{"verdict_id":"verdict","head_sha":"head","total_count":1,"routed_count":1,"remaining_count":0,"destinations":[{"work_item_id":"followup","action":"follow_up_after_merge","finding_ids":["finding"],"kind":"chore","status":"todo","title":"Reconnect coverage"}]}}}
        """)
        client.consumeLineForTesting("""
        {"request_id":"request","payload":{"type":"non_blocking_review_findings_routing_rejected","work_item_id":"parent","verdict_id":"verdict","reason":"stale_head","message":"The PR head changed."}}
        """)
        await fulfillment(of: [received], timeout: 5)
    }

    func testRoutedBadgeUsesEngineSummaryAndKeepsFindingsReadable() throws {
        var parent = task()
        parent.aiReviewState = "reviewed_all_clear"
        let label = "AI review: 4 findings queued as follow-up"
        parent.aiReviewBadge = try XCTUnwrap(AIReviewBadgePresentation.parse([
            "label": label, "system_image": "checkmark.circle", "tooltip": "All findings were queued after merge.",
            "finding_count": 4,
            "non_blocking_routing": ["verdict_id": "verdict", "head_sha": "reviewed-head", "total_count": 4,
                                      "remaining_count": 0, "routed_count": 4],
        ]))
        let card = WorkCardSnapshot.build(task: parent, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(card.statuses.first { $0.id == .aiReview }?.summary, label)
        let model = ChatViewModel(socketPath: "/tmp/review-routing-test.sock")
        model.engine.simulateConnectedForTesting = true
        let actions = WorkCardPopoverActions.make(task: parent, model: model, showsMergeWhenReady: true, isRequestingMerge: false)
        XCTAssertNotNil(actions.onRequestMerge, "Routing does not remove the merge action")
        XCTAssertNil(actions.onRouteFindings, "Already-routed findings must not offer another whole-set action")
        try XCTUnwrap(actions.onRevealFindings)()
        XCTAssertEqual(model.reviewFindingRouting.presentedItemId, parent.id)
    }

    func testEmptySelectionAndForeignReplyCannotRouteFindings() throws {
        let engine = EngineClient(socketPath: "/tmp/review-routing-test.sock")
        engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        engine.outboundRecorder = { requests.append($0) }
        let store = ReviewFindingRoutingStore()
        store.open(task: task(), action: nil, engine: engine)
        store.receive(.snapshot(snapshot()), requestId: "unrelated-request", engine: engine)
        XCTAssertNil(store.sessions["parent"]?.snapshot)
        store.receive(.snapshot(snapshot()), requestId: store.sessions["parent"]?.requestId, engine: engine)
        store.sessions["parent"]?.selected = []
        store.route("parent", action: .fixInPr, engine: engine)
        XCTAssertEqual(requests.count, 1)
        store.sessions["parent"]?.selected = ["foreign-finding"]
        store.route("parent", action: .followUpAfterMerge, engine: engine)
        XCTAssertEqual(requests.count, 1)
    }

    func testSelectedFindingsPinBothMutationsToTheDisplayedReview() throws {
        for action in ReviewFindingAction.allCases {
            let engine = EngineClient(socketPath: "/tmp/review-routing-test.sock")
            engine.simulateConnectedForTesting = true
            var requests: [[String: Any]] = []
            engine.outboundRecorder = { requests.append($0) }
            let store = ReviewFindingRoutingStore()
            store.open(task: task(), action: nil, engine: engine)
            store.receive(.snapshot(snapshot()), requestId: store.sessions["parent"]?.requestId, engine: engine)
            store.sessions["parent"]?.selected = ["finding-b"]
            store.route("parent", action: action, engine: engine)
            let request = try XCTUnwrap(requests.last)
            XCTAssertEqual(request["type"] as? String, action.requestType)
            XCTAssertEqual(request["head_sha"] as? String, "reviewed-head")
            XCTAssertEqual(request["verdict_id"] as? String, "verdict")
            XCTAssertEqual(request["finding_ids"] as? [String], ["finding-b"])
            let requestCount = requests.count
            store.route("parent", action: action, engine: engine)
            XCTAssertEqual(requests.count, requestCount, "Double clicks must not send a second mutation")

            let destination = ReviewFindingDestination(workItemId: "destination", action: action,
                findingIds: ["finding-b"], kind: "chore", status: "todo", title: "Cover reconnect behavior")
            let summary = ReviewFindingRoutingSummary(verdictId: "verdict", headSha: "reviewed-head",
                remainingCount: 1, routedCount: 1, totalCount: 2, destinations: [destination])
            store.receive(.routed(.init(workItemId: "parent", verdictId: "verdict", headSha: "reviewed-head", summary: summary)),
                          requestId: store.sessions["parent"]?.requestId, engine: engine)
            let session = try XCTUnwrap(store.sessions["parent"])
            XCTAssertFalse(session.busy)
            XCTAssertEqual(session.snapshot?.destinations, [destination])
            XCTAssertEqual(session.snapshot?.findings.last?.route?.destinationTaskId, "destination")
            XCTAssertEqual(session.eligibleIds, ["finding-a"])
            XCTAssertTrue(session.selected.isEmpty)
        }
    }

    func testPopoverRoutesAllRemainingButNeverWhenCapabilityIsDisabled() throws {
        for enabled in [true, false] {
            let engine = EngineClient(socketPath: "/tmp/review-routing-test.sock")
            engine.simulateConnectedForTesting = true
            var requests: [[String: Any]] = []
            engine.outboundRecorder = { requests.append($0) }
            let store = ReviewFindingRoutingStore()
            store.open(task: task(), action: .followUpAfterMerge, engine: engine)
            var reply = snapshot(enabled: enabled)
            reply.findings[0].route = .init(destinationTaskId: "existing", action: .fixInPr,
                                           destinationStatus: "todo", destinationTitle: "Existing revision")
            store.receive(.snapshot(reply), requestId: store.sessions["parent"]?.requestId, engine: engine)
            XCTAssertEqual(requests.count, enabled ? 2 : 1)
            if enabled { XCTAssertEqual(requests.last?["finding_ids"] as? [String], ["finding-b"]) }
        }
    }

    func testDisconnectAndRejectionRequireReloadAndIgnoreLateReplies() throws {
        let engine = EngineClient(socketPath: "/tmp/review-routing-test.sock")
        engine.simulateConnectedForTesting = true
        let store = ReviewFindingRoutingStore()
        store.open(task: task(), action: nil, engine: engine)
        let oldRequest = store.sessions["parent"]?.requestId
        store.disconnect()
        store.receive(.snapshot(snapshot()), requestId: oldRequest, engine: engine)
        XCTAssertNil(store.sessions["parent"]?.snapshot)
        XCTAssertNotNil(store.sessions["parent"]?.error)
        store.reload("parent", engine: engine)
        store.receive(.snapshot(snapshot()), requestId: store.sessions["parent"]?.requestId, engine: engine)
        XCTAssertEqual(store.sessions["parent"]?.canRoute, true)
        store.route("parent", action: .fixInPr, engine: engine)
        store.receive(.rejected(workItemId: "parent", message: "The PR head changed."),
                      requestId: store.sessions["parent"]?.requestId, engine: engine)
        XCTAssertEqual(store.sessions["parent"]?.canRoute, false)
        XCTAssertEqual(store.sessions["parent"]?.error, "The PR head changed.")
    }

    func testClosingReaderBeforeLoadDoesNotSubmitAutomaticAction() {
        let engine = EngineClient(socketPath: "/tmp/review-routing-test.sock")
        engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        engine.outboundRecorder = { requests.append($0) }
        let store = ReviewFindingRoutingStore()
        store.open(task: task(), action: .fixInPr, engine: engine)
        store.presentedItemId = nil
        store.receive(.snapshot(snapshot()), requestId: store.sessions["parent"]?.requestId, engine: engine)
        XCTAssertEqual(requests.count, 1)
    }

    private func snapshot(enabled: Bool = true) -> ReviewFindingsSnapshot {
        ReviewFindingsSnapshot(workItemId: "parent", verdictId: "verdict", headSha: "reviewed-head",
            prUrl: task().prURL, routingEnabled: enabled,
            findings: ["finding-a", "finding-b"].map {
                SelectableReviewFinding(id: $0, category: "coverage", confidence: "high", detail: "Cover reconnects.",
                    file: "Sources/Connection.swift", severity: "low", title: "Test reconnects", location: nil, route: nil)
            }, destinations: nil)
    }

    private func task() -> WorkTask {
        WorkTask(id: "parent", productID: "product", projectID: nil, kind: "chore", name: "Connection handling",
            description: "", status: "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4926", deletedAt: nil, createdAt: "", updatedAt: "")
    }
}
