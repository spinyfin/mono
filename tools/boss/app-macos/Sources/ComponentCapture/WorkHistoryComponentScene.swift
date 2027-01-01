import SwiftUI

/// Reference worked example for the component screenshot harness.
///
/// Renders the real `NavigatorDetailTabBar` and `WorkNavigatorHistory` (with
/// `WorkHistoryTimeline`, `WorkHistoryEventRow`, and `WorkItemCostSection`)
/// across populated, expanded-details, single, empty, error, and disabled
/// states, without building or launching `Boss.app`.
@MainActor
enum WorkHistoryComponentScene {
    static let defaultSize = CGSize(width: 860, height: 850)

    static let supportedStates = [
        "populated",
        "details",
        "single",
        "empty",
        "error",
        "disabled-empty",
        "attempts",
        "attempts-details",
        "routed-before",
        "routed-single",
        "routed-multiple",
        "routed-details",
        "merge-before",
        "merge",
        "merge-details",
        "merge-kinds",
        "drafts-before",
        "drafts",
        "lifecycle",
    ]

    static let scene = ComponentCaptureScene(
        name: "work-history",
        summary: "Work item History tab: compact timeline and disclosure rows",
        defaultSize: defaultSize,
        states: supportedStates,
        stateAliases: ["history"] + supportedStates.map { "history-\($0)" },
        makeView: { context in
            let fixtureState = canonicalFixtureState(from: context.state)
            return AnyView(makeView(state: fixtureState, size: context.size))
        }
    )

    /// Map short harness state names (`populated`, `details`, `empty`, …) to
    /// `WorkHistoryCaptureFixture`'s state keys; full `history-*` keys pass
    /// through unchanged.
    static func canonicalFixtureState(from rawState: String?) -> String {
        switch rawState {
        case nil, "", "populated", "history":
            return "history"
        case let value? where value.hasPrefix("history-"):
            return value
        case let value?:
            return "history-\(value)"
        }
    }

    /// Build the real `WorkNavigatorHistory` view backed by bounded fixture
    /// data and a disconnected `ChatViewModel`. Shared by both the headless
    /// component harness and `BossHistoryCapture`.
    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        var task = WorkTask(
            id: "history-fixture",
            productID: "fixture",
            projectID: nil,
            kind: "chore",
            name: "Improve keyboard routing",
            description: "Keep keyboard navigation consistent across the detail pane.",
            status: "in_review",
            priority: "medium",
            ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879",
            deletedAt: nil,
            createdAt: "2026-12-13T16:00:00Z",
            updatedAt: "2026-12-14T17:30:00Z"
        )
        task.reviewGuideReadableVersionId = "guide-fixture"
        model.taskIndexByID = [task.id: task]
        model.selectedWorkProductID = task.productID
        model.choresByProductID[task.productID] = [task]
        model.navigator.tab = .history

        let history = WorkHistoryCaptureFixture.history(task: task, state: state)
        model.workItemHistories[task.id] = WorkItemHistoryState(report: history)
        if state == "history-disabled-empty" {
            model.workItemHistories[task.id]?.report = nil
        }
        model.workItemCosts[task.id] = WorkItemCostSessionState(report: history.summary.cost)
        BossDefaults.store.set(state == "history-details", forKey: WorkItemCostDetailsPreference.key)
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { payload in
            let type = payload["type"] as? String
            if type == "get_execution_route_decisions" {
                DispatchQueue.main.async {
                    let executionId = payload["execution_id"] as? String ?? ""
                    let requestID = model.executionRoutes[executionId]?.pendingRequestId
                    model.receiveExecutionRouteDecisions(
                        executionId: executionId, decisions: [], requestId: requestID
                    )
                }
                return
            }
            guard type == "get_work_item_history" else { return }
            DispatchQueue.main.async {
                let requestID = model.workItemHistories[task.id]?.pendingRequestId
                if state.hasPrefix("history-disabled") {
                    _ = model.receiveWorkItemHistoryError(
                        message: "work-item history RPC is disabled (`work_item_history_rpc` is off)",
                        requestId: requestID
                    )
                } else if state == "history-error" {
                    _ = model.receiveWorkItemHistoryError(
                        message: "The engine did not answer in time.",
                        requestId: requestID
                    )
                } else {
                    model.receiveWorkItemHistory(history, requestId: requestID)
                }
            }
        }

        let count = state == "history-empty" ? 0 : state == "history-single" ? 1 : 5
        model.executionsByTaskID[task.id] = (0..<count).map { index in
            ExecutionVM(
                id: "execution-\(index)",
                workItemId: task.id,
                kind: index == 0 ? "chore_implementation" : index == 4 ? "pr_review_guide" : "pr_review",
                status: "completed",
                driver: "codex",
                model: "gpt-6.2-sol",
                effortLevel: "high",
                runId: "run-\(index)",
                startedAt: "1797267600",
                endedAt: "1797269400",
                startedDate: Date(timeIntervalSince1970: 1797267600),
                endedDate: Date(timeIntervalSince1970: 1797269400)
            )
        }
        if state == "history-error" {
            model.executionsLoadFailureByTaskID[task.id] = "The engine did not answer in time."
            model.workItemHistories[task.id]?.error = "The engine did not answer in time."
        }

        let context = NavigatorDetailContext(model: model, root: task, ask: nil, isReadOnly: false)
        return VStack(alignment: .leading, spacing: 16) {
            Text(task.name).font(.title2.bold())
            NavigatorDetailTabBar(
                tabs: [.activity, .agent, .review, .history],
                selection: .constant(.history),
                actionCount: 0
            )
            WorkNavigatorHistory(
                context: context,
                initiallyExpandedEventID: state == "history-details" ? "event-2"
                    : state == "history-attempts-details" ? "event-4"
                    : state == "history-routed-details" ? "event-1"
                    : state == "history-merge-details" ? "event-8" : nil
            )
        }
        .padding(24)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
