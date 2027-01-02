import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class TokenUsageRoutingTests: XCTestCase {
    func testListRequestIsFlattenedAndIgnoresStaleReplies() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-routing-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.requestRouteDecisions(RouteDecisionFilter(
            driver: "codex",
            workClass: "revision_ci",
            basis: "weighted",
            mode: "shadow",
            sinceEpochS: 100,
            untilEpochS: 200,
            limit: 200
        ), selection: "a")
        let old = try XCTUnwrap(model.routeDecisions.pendingRequestId)
        XCTAssertEqual(sent.last?["type"] as? String, "list_route_decisions")
        XCTAssertEqual(sent.last?["driver"] as? String, "codex")
        XCTAssertEqual(sent.last?["work_class"] as? String, "revision_ci")
        XCTAssertNil(sent.last?["filter"])

        model.routeDecisions.invalidatePending(clearingReport: true)
        model.requestRouteDecisions(RouteDecisionFilter(mode: "enforce", sinceEpochS: 300, untilEpochS: 400, limit: 50), selection: "b")
        let current = try XCTUnwrap(model.routeDecisions.pendingRequestId)
        XCTAssertEqual(sent.last?["mode"] as? String, "enforce")
        model.applyEventForTest(.routeDecisions(decisions: RouteDecisionFixtures.populatedList(), requestId: old))
        XCTAssertNil(model.routeDecisions.report)
        model.applyEventForTest(.routeDecisions(decisions: RouteDecisionFixtures.populatedList(), requestId: current))
        XCTAssertEqual(model.routeDecisions.report?.count, 5)
        XCTAssertTrue(model.receiveTokenUsageError(message: "query failed", requestId: current) == false)
        model.requestRouteDecisions(RouteDecisionFilter(), selection: "b")
        let failed = try XCTUnwrap(model.routeDecisions.pendingRequestId)
        XCTAssertTrue(model.receiveTokenUsageError(message: "query failed", requestId: failed))
        XCTAssertEqual(model.routeDecisions.error, "query failed")
        model.failTokenUsageOnDisconnect()
        XCTAssertFalse(model.routeDecisions.loading)
        XCTAssertNotNil(model.routeDecisions.error)
    }

    func testWorkItemRoutesLoadExecutionsThenWriteBackPerExecution() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-routing-item-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.requestWorkItemRoutes(workItemId: "item")
        XCTAssertEqual(sent.last?["type"] as? String, "list_executions")
        XCTAssertEqual(sent.last?["work_item_id"] as? String, "item")

        model.executionsByTaskID["item"] = [
            ExecutionVM(
                id: "execution-0",
                workItemId: "item",
                kind: "ci_remediation",
                status: "completed",
                driver: "codex",
                model: "gpt-6.1-sol",
                effortLevel: "medium",
                runId: "run-0",
                startedAt: "100",
                endedAt: "200",
                startedDate: nil,
                endedDate: nil
            )
        ]
        model.requestWorkItemRoutes(workItemId: "item")
        XCTAssertEqual(sent.last?["type"] as? String, "get_execution_route_decisions")
        XCTAssertEqual(sent.last?["execution_id"] as? String, "execution-0")
        let request = try XCTUnwrap(model.executionRoutes["execution-0"]?.pendingRequestId)
        XCTAssertTrue(model.executionRoutes["execution-0"]?.loading == true)

        let decision = RouteDecisionFixtures.weighted()
        model.applyEventForTest(.executionRouteDecisions(
            executionId: "execution-0",
            decisions: [decision],
            requestId: request
        ))
        XCTAssertEqual(model.executionRoutes["execution-0"]?.report, [decision])
        XCTAssertFalse(model.executionRoutes["execution-0"]?.loading == true)

        let lines = WorkItemRouteLine.lines(
            executions: model.executionsByTaskID["item"] ?? [],
            routes: model.executionRoutes
        )
        XCTAssertEqual(lines.count, 1)
        XCTAssertTrue(lines[0].text.hasPrefix("CI Remediation (shadow, not applied): Would choose Codex"))
        XCTAssertEqual(lines[0].note, "Legacy chose Claude")
    }

    func testWorkItemLinesCoverLoadingErrorAndMissing() {
        let execution = ExecutionVM(
            id: "execution-0",
            workItemId: "item",
            kind: "chore_implementation",
            status: "completed",
            driver: "codex",
            model: nil,
            effortLevel: nil,
            runId: nil,
            startedAt: nil,
            endedAt: nil,
            startedDate: nil,
            endedDate: nil
        )
        var loading = RouteDecisionSessionState()
        loading.loading = true
        XCTAssertEqual(
            WorkItemRouteLine.lines(executions: [execution], routes: ["execution-0": loading]).first?.text,
            "Chore Implementation: Loading"
        )
        var failed = RouteDecisionSessionState()
        failed.error = "timed out"
        XCTAssertEqual(
            WorkItemRouteLine.lines(executions: [execution], routes: ["execution-0": failed]).first?.text,
            "Chore Implementation: timed out"
        )
        XCTAssertEqual(
            WorkItemRouteLine.lines(executions: [execution], routes: [:]).first?.text,
            "Chore Implementation: No route recorded"
        )
    }

    func testChangedSelectionClearsRowsAndSameSelectionKeepsThem() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-routing-sel-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { _ in }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.requestRouteDecisions(RouteDecisionFilter(), selection: "7d")
        model.receiveRouteDecisions(
            RouteDecisionFixtures.populatedList(),
            requestId: model.routeDecisions.pendingRequestId
        )
        model.requestRouteDecisions(RouteDecisionFilter(), selection: "7d")
        XCTAssertEqual(model.routeDecisions.report?.count, 5)

        model.requestRouteDecisions(RouteDecisionFilter(driver: "codex"), selection: "7d-codex")
        XCTAssertNil(model.routeDecisions.report)
        XCTAssertTrue(model.routeDecisions.loading)

        model.receiveRouteDecisions(
            RouteDecisionFixtures.populatedList(),
            requestId: model.routeDecisions.pendingRequestId
        )
        model.isConnected = false
        model.requestRouteDecisions(RouteDecisionFilter(), selection: "30d")
        XCTAssertNil(model.routeDecisions.report)
        XCTAssertFalse(model.routeDecisions.loading)
    }

    func testRouteSectionPicksUpNewExecutionsAndNewerDecisions() async throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-route-live-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }
        func count(_ type: String) -> Int { sent.filter { $0["type"] as? String == type }.count }
        func invalidate() async {
            model.scheduleRefetch(productID: "product", scope: .executions, flow: .reconnect, itemIDs: ["item"])
            let settled = await model.waitForRefetchBurstsForTest()
            XCTAssertTrue(settled)
        }
        func reply(_ decisions: [RouteDecision]) {
            model.applyEventForTest(.executionRouteDecisions(
                executionId: "execution-0",
                decisions: decisions,
                requestId: model.executionRoutes["execution-0"]?.pendingRequestId
            ))
        }
        let execution = ExecutionVM(
            id: "execution-0", workItemId: "item", kind: "ci_remediation", status: "running",
            driver: "claude", model: nil, effortLevel: nil, runId: nil, startedAt: nil, endedAt: nil,
            startedDate: nil, endedDate: nil
        )

        let token = UUID()
        model.beginRouteConsumer(workItemId: "item", token: token)
        XCTAssertTrue(model.hasLiveExecutionsConsumer(taskID: "item"))
        model.applyEventForTest(.executionsList(taskId: "item", executions: []))
        XCTAssertEqual(count("get_execution_route_decisions"), 0)

        // An initially empty list gains an execution.
        await invalidate()
        XCTAssertEqual(count("list_executions"), 2)
        model.applyEventForTest(.executionsList(taskId: "item", executions: [execution]))
        XCTAssertEqual(count("get_execution_route_decisions"), 1)

        // An update while that request is in flight is asked again afterwards.
        model.applyEventForTest(.executionsList(taskId: "item", executions: [execution]))
        XCTAssertEqual(count("get_execution_route_decisions"), 1)
        reply([RouteDecisionFixtures.weighted(id: 1)])
        XCTAssertEqual(count("get_execution_route_decisions"), 2)
        reply([RouteDecisionFixtures.weighted(id: 1)])

        // The same execution gains a newer decision; Refresh picks it up.
        model.refreshWorkItemRoutes(workItemId: "item")
        model.applyEventForTest(.executionsList(taskId: "item", executions: [execution]))
        XCTAssertEqual(count("get_execution_route_decisions"), 3)
        reply([RouteDecisionFixtures.weighted(id: 2), RouteDecisionFixtures.weighted(id: 1)])
        XCTAssertEqual(model.executionRoutes["execution-0"]?.report?.first?.id, 2)

        model.endRouteConsumer(workItemId: "item", token: token)
        XCTAssertFalse(model.hasOpenExecutionsConsumer(taskID: "item"))
    }

    func testRenderRoutingStates() throws {
        let decisions = RouteDecisionFixtures.populatedList()
        try render(
            TokenUsageRoutingView(
                decisions: decisions,
                loading: false,
                error: nil,
                connected: true,
                driver: .constant(nil),
                workClass: .constant(nil),
                basis: .constant(nil),
                mode: .constant(nil),
                expandedIDs: [decisions[0].id]
            ),
            name: "routing-populated-expanded"
        )
        try render(
            TokenUsageRoutingView(
                decisions: [],
                loading: false,
                error: nil,
                connected: true,
                driver: .constant(nil),
                workClass: .constant(nil),
                basis: .constant(nil),
                mode: .constant(nil)
            ),
            name: "routing-empty"
        )
        try render(
            TokenUsageRoutingView(
                decisions: [],
                loading: false,
                error: "The engine did not answer in time.",
                connected: true,
                driver: .constant(nil),
                workClass: .constant(nil),
                basis: .constant(nil),
                mode: .constant(nil)
            ),
            name: "routing-error"
        )
    }

    func testRenderWorkItemRouteSection() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-route-section-\(UUID().uuidString).sock")
        model.executionsByTaskID["item"] = [
            ExecutionVM(
                id: "execution-0",
                workItemId: "item",
                kind: "ci_remediation",
                status: "completed",
                driver: "codex",
                model: "gpt-6.1-sol",
                effortLevel: "medium",
                runId: "run-0",
                startedAt: "100",
                endedAt: "200",
                startedDate: nil,
                endedDate: nil
            )
        ]
        var session = RouteDecisionSessionState()
        session.report = [RouteDecisionFixtures.weighted()]
        session.receivedAt = Date()
        model.executionRoutes["execution-0"] = session
        let store = BossDefaults.store
        let key = WorkItemRouteDetailsPreference.key
        let previous = store.object(forKey: key)
        defer {
            if let previous { store.set(previous, forKey: key) }
            else { store.removeObject(forKey: key) }
        }
        store.set(true, forKey: key)
        try render(
            WorkItemRouteSection(model: model, workItemId: "item"),
            name: "work-item-route-expanded",
            width: 360,
            height: 280
        )
    }

    func testExpandedRouteListFitsItsContentUpToTheCap() {
        let store = BossDefaults.store
        let key = WorkItemRouteDetailsPreference.key
        let previous = store.object(forKey: key)
        defer {
            if let previous { store.set(previous, forKey: key) }
            else { store.removeObject(forKey: key) }
        }
        store.set(true, forKey: key)

        func height(executionCount: Int) -> CGFloat {
            let model = ChatViewModel(socketPath: "/tmp/boss-route-height-\(UUID().uuidString).sock")
            model.executionsByTaskID["item"] = (0..<executionCount).map { index in
                ExecutionVM(
                    id: "execution-\(index)", workItemId: "item", kind: "ci_remediation", status: "completed",
                    driver: "codex", model: nil, effortLevel: nil, runId: nil, startedAt: nil, endedAt: nil,
                    startedDate: nil, endedDate: nil
                )
            }
            let host = NSHostingController(rootView: WorkItemRouteSection(model: model, workItemId: "item"))
            return host.sizeThatFits(in: CGSize(width: 600, height: 2000)).height
        }

        let single = height(executionCount: 1)
        let long = height(executionCount: 24)
        XCTAssertLessThan(single, 120, "a short list must not reserve the whole cap")
        XCTAssertGreaterThan(long, 240, "a long list grows to the cap")
        XCTAssertLessThan(long, 320, "a long list scrolls instead of growing past the cap")
    }

    private func render<V: View>(_ view: V, name: String, width: CGFloat = 1180, height: CGFloat = 820) throws {
        let host = NSHostingView(rootView: view.padding().frame(width: width, height: height).background(Color(nsColor: .windowBackgroundColor)))
        host.frame = NSRect(x: 0, y: 0, width: width, height: height)
        host.appearance = NSAppearance(named: .aqua)
        host.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        let root = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] ?? NSTemporaryDirectory()
        let url = URL(fileURLWithPath: root).appendingPathComponent(name + ".png")
        try data.write(to: url)
        XCTAssertGreaterThan(data.count, 10_000, "render must contain the actual UI")
    }
}
