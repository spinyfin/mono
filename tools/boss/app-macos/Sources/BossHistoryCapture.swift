import AppKit
import SwiftUI

/// Renders the real detail components without connecting to an engine.
@MainActor
enum BossHistoryCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.engine.onEvent = nil
        var task = WorkTask(
            id: "history-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "Keep keyboard navigation consistent across the detail pane.",
            status: "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-13T16:00:00Z", updatedAt: "2026-12-14T17:30:00Z"
        )
        task.reviewGuideReadableVersionId = "guide-fixture"
        model.taskIndexByID = [task.id: task]
        model.selectedWorkProductID = task.productID
        model.choresByProductID[task.productID] = [task]
        model.navigator.tab = .history
        let history = WorkHistoryCaptureFixture.history(task: task, state: state)
        model.workItemHistories[task.id] = WorkItemHistoryState(report: history)
        if state == "history-disabled-empty" { model.workItemHistories[task.id]?.report = nil }
        model.workItemCosts[task.id] = WorkItemCostSessionState(report: history.summary.cost)
        BossDefaults.store.set(state == "history-details", forKey: WorkItemCostDetailsPreference.key)
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { payload in
            guard payload["type"] as? String == "get_work_item_history" else { return }
            DispatchQueue.main.async {
                let requestID = model.workItemHistories[task.id]?.pendingRequestId
                if state.hasPrefix("history-disabled") {
                    _ = model.receiveWorkItemHistoryError(
                        message: "work-item history RPC is disabled (`work_item_history_rpc` is off)",
                        requestId: requestID
                    )
                } else if state == "history-error" {
                    _ = model.receiveWorkItemHistoryError(message: "The engine did not answer in time.", requestId: requestID)
                } else {
                    model.receiveWorkItemHistory(history, requestId: requestID)
                }
            }
        }
        let count = state == "history-empty" ? 0 : state == "history-single" ? 1 : 5
        model.executionsByTaskID[task.id] = (0..<count).map { index in
            ExecutionVM(id: "execution-\(index)", workItemId: task.id,
                        kind: index == 0 ? "chore_implementation" : index == 4 ? "pr_review_guide" : "pr_review",
                        status: "completed", driver: "codex", model: "gpt-6.2-sol", effortLevel: "high",
                        runId: "run-\(index)", startedAt: "1797267600", endedAt: "1797269400",
                        startedDate: Date(timeIntervalSince1970: 1797267600),
                        endedDate: Date(timeIntervalSince1970: 1797269400))
        }
        if state == "history-error" {
            model.executionsLoadFailureByTaskID[task.id] = "The engine did not answer in time."
            model.workItemHistories[task.id]?.error = "The engine did not answer in time."
        }
        let context = NavigatorDetailContext(model: model, root: task, ask: nil, isReadOnly: false)
        let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 860, height: 850)
        let view = VStack(alignment: .leading, spacing: 16) {
            Text(task.name).font(.title2.bold())
            NavigatorDetailTabBar(tabs: [.activity, .agent, .review, .history],
                                  selection: .constant(.history), actionCount: 0)
            WorkNavigatorHistory(context: context, initiallyExpandedEventID: state == "history-details" ? "event-2" : nil)
        }
        .padding(24)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.title = "History [isolated capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("history capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
