import AppKit
import SwiftUI

/// Quiet popover fixture with eight executions, partial coverage and missing classes.
@MainActor
enum BossWorkItemCostCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let task = WorkTask(
            id: "cost-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Compact work item details", description: "Keep the useful fields easy to reach.",
            status: "done", priority: "medium", ordinal: 0, prURL: nil, deletedAt: nil,
            createdAt: "2026-11-01T12:00:00Z", updatedAt: "2026-11-01T12:00:00Z"
        )
        let measurement = CostMeasurement(
            usageUnavailable: [], tokensPartial: true, containsGross: false, agentActiveMs: 90_000, runsWithActiveTime: 1,
            cacheCreationTokens: nil, cacheReadTokens: 40_000, estimatedUsdPartial: true,
            inputTokens: 10_000, outputTokens: 20_000, runsMeasured: 4, runsTotal: 8,
            runsUnmeasured: 4, runsZero: 0, totalTokens: 70_000, estimatedUsd: 0.42
        )
        let executions = (1...8).map { index in
            var usage = measurement
            usage.totalTokens = Int64(index * 1000)
            return ExecutionCostRow(
                executionId: "cost-execution-\(index)", kind: "implementation",
                models: ["sonnet"], status: "completed", measurement: usage
            )
        }
        model.workItemCosts[task.id] = WorkItemCostSessionState(report: TaskCostReport(
            workItemId: task.id, shortId: nil, byExecution: executions,
            generatedAtEpochS: 1_800_000_000, name: task.name, overall: measurement,
            pricingGaps: [], revisionsIncluded: 2,
            firstRunCreatedAtEpochS: 1_799_900_000, lastRunCreatedAtEpochS: 1_800_000_000
        ))
        BossDefaults.store.set(false, forKey: TokenUsageEstimatePreference.key)
        BossDefaults.store.set(CommandLine.arguments.contains("--capture-cost-expanded"), forKey: WorkItemCostDetailsPreference.key)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 360, height: 1000),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Work item detail [isolated capture]"
        captureWindow.contentView = NSHostingView(rootView:
            WorkCardPopoverView(model: model, task: task)
                .frame(maxHeight: .infinity, alignment: .top)
        )
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("work item cost capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
