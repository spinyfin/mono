import SwiftUI

/// Work-item route section in isolation, in the card popover, and on the
/// History tab, with fixture executions and stored decisions.
@MainActor
enum WorkItemRouteComponentScene {
    static let defaultSize = CGSize(width: 860, height: 850)

    static let scene = ComponentCaptureScene(
        name: "work-item-route",
        summary: "Work item route section beside cost",
        defaultSize: defaultSize,
        states: [
            "compact",
            "expanded-single",
            "expanded-multiple",
            "empty",
            "error",
            "popover",
            "history",
        ],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "compact", size: context.size))
        }
    )

    private static func makeView(state: String, size: CGSize) -> some View {
        let seed = seededModel(state: state)
        let model = seed.model
        let task = seed.task
        BossDefaults.store.set(
            state == "expanded-single" || state == "expanded-multiple"
                || state == "popover" || state == "history" || state == "error" || state == "empty",
            forKey: WorkItemRouteDetailsPreference.key
        )
        let content: AnyView
        switch state {
        case "popover":
            content = AnyView(
                WorkCardPopoverView(model: model, task: task)
                    .frame(width: size.width, height: size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        case "history":
            let context = NavigatorDetailContext(model: model, root: task, ask: nil, isReadOnly: false)
            content = AnyView(
                VStack(alignment: .leading, spacing: 16) {
                    Text(task.name).font(.title2.bold())
                    NavigatorDetailTabBar(
                        tabs: [.activity, .agent, .review, .history],
                        selection: .constant(.history),
                        actionCount: 0
                    )
                    WorkNavigatorHistory(context: context)
                }
                .padding(24)
                .frame(width: size.width, height: size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        default:
            content = AnyView(
                WorkItemRouteSection(model: model, workItemId: task.id)
                    .padding(16)
                    .frame(width: size.width, height: size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
        return content
    }

    private static func seededModel(state: String) -> (model: ChatViewModel, task: WorkTask) {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        var task = WorkTask(
            id: "route-fixture",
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
        task.shortID = 42
        task.reviewGuideReadableVersionId = "guide-fixture"
        model.taskIndexByID = [task.id: task]
        model.selectedWorkProductID = task.productID
        model.choresByProductID[task.productID] = [task]
        model.navigator.tab = .history

        let executions: [ExecutionVM]
        switch state {
        case "empty":
            executions = []
        case "expanded-single", "compact", "error":
            executions = [execution(index: 0, kind: "ci_remediation")]
        case "popover", "history":
            executions = (0..<24).map { execution(index: $0, kind: "ci_remediation") }
        default:
            executions = [
                execution(index: 0, kind: "ci_remediation"),
                execution(index: 1, kind: "chore_implementation"),
                execution(index: 2, kind: "pr_review"),
            ]
        }
        model.executionsByTaskID[task.id] = executions
        model.products = [
            WorkProduct(
                id: "fixture",
                name: "Boss",
                slug: "boss",
                description: "",
                repoRemoteURL: "git@github.com:spinyfin/mono.git",
                status: "active",
                createdAt: "2026-12-13T16:00:00Z",
                updatedAt: "2026-12-14T17:30:00Z"
            )
        ]

        if state == "error" {
            var session = RouteDecisionSessionState()
            session.error = "The engine did not answer in time."
            model.executionRoutes["execution-0"] = session
        } else {
            let decisions = [
                RouteDecisionFixtures.weighted(),
                RouteDecisionFixtures.wait(id: 21, executionId: "execution-1"),
                RouteDecisionFixtures.enforcedPin(id: 22, executionId: "execution-2"),
            ]
            for execution in executions {
                let matching = decisions.filter { $0.executionId == execution.id }
                var session = RouteDecisionSessionState()
                session.report = matching
                session.receivedAt = Date()
                model.executionRoutes[execution.id] = session
            }
        }

        let history = WorkHistoryCaptureFixture.history(task: task, state: "history")
        model.workItemHistories[task.id] = WorkItemHistoryState(report: history)
        model.workItemCosts[task.id] = WorkItemCostSessionState(report: history.summary.cost)

        if state == "empty" {
            // No executions, so a connect does not fire route requests. Mark
            // connected so the empty copy is "No decisions", not "Offline".
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
        }
        if state == "history" || state == "popover" {
            let seededRoutes = model.executionRoutes
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
            model.engine.outboundRecorder = { payload in
                let type = payload["type"] as? String
                if type == "get_execution_route_decisions" {
                    DispatchQueue.main.async {
                        let executionId = payload["execution_id"] as? String ?? ""
                        let requestID = model.executionRoutes[executionId]?.pendingRequestId
                        model.receiveExecutionRouteDecisions(
                            executionId: executionId,
                            decisions: seededRoutes[executionId]?.report ?? [],
                            requestId: requestID
                        )
                    }
                    return
                }
                if type == "get_work_item_history" {
                    DispatchQueue.main.async {
                        let requestID = model.workItemHistories[task.id]?.pendingRequestId
                        model.receiveWorkItemHistory(history, requestId: requestID)
                    }
                    return
                }
                if type == "get_work_item_cost_report" {
                    DispatchQueue.main.async {
                        let requestID = model.workItemCosts[task.id]?.pendingRequestId
                        model.receiveWorkItemCost(history.summary.cost, requestId: requestID)
                    }
                }
            }
        }
        return (model, task)
    }

    private static func execution(index: Int, kind: String) -> ExecutionVM {
        ExecutionVM(
            id: "execution-\(index)",
            workItemId: "route-fixture",
            kind: kind,
            status: "completed",
            driver: index == 2 ? "claude" : "codex",
            model: index == 2 ? "sonnet" : "gpt-6.1-sol",
            effortLevel: "medium",
            runId: "run-\(index)",
            startedAt: "1797267600",
            endedAt: "1797269400",
            startedDate: Date(timeIntervalSince1970: 1_797_267_600),
            endedDate: Date(timeIntervalSince1970: 1_797_269_400)
        )
    }
}
