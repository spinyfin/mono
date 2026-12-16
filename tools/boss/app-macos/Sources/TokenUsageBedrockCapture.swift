import AppKit
import SwiftUI

/// Real usage views with deterministic Bedrock reports; no engine or AWS access.
@MainActor
enum TokenUsageBedrockCapture {
    private static var window: NSWindow?
    nonisolated static let modelID = "global.amazon.ergo-1.0"
    nonisolated static let start: Int64 = 1_797_033_600

    nonisolated static func measurement() -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: nil,
            cacheCreationTokens: 400_000, cacheReadTokens: 10_000_000,
            estimatedUsdPartial: false, inputTokens: 2_000_000, outputTokens: 100_000,
            runsMeasured: 1, runsTotal: 1, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 12_500_000, estimatedUsd: 3.10
        )
    }

    nonisolated static func series(byModel: Bool = false, multiple: Bool = false) -> TokenUsageSeriesReport {
        var report = TokenUsageCapture.agy3pFixtureReport()
        let key = byModel ? modelID : "bedrock"
        var cell = report.buckets[0].cells[0]
        cell.group = key
        cell.measurement = measurement()
        cell.ratios = UsageRatios(tokensPerRun: 12_500_000, usdPerRun: 3.10)
        cell.shareOfBucketTotalTokens = 1
        report.groups = [key]
        report.groupLabels = [key: key]
        report.groupBy = byModel ? .model : .driver
        report.buckets[0].cells = [cell]
        if multiple {
            var second = cell
            second.group = byModel ? "us.amazon.ergo-1.0" : "claude"
            second.shareOfBucketTotalTokens = 0.5
            report.buckets[0].cells[0].shareOfBucketTotalTokens = 0.5
            if byModel {
                second.measurement.estimatedUsd = 3.41
                second.ratios.usdPerRun = 3.41
            }
            report.groups.append(second.group)
            report.groupLabels[second.group] = second.group
            report.buckets[0].cells.append(second)
        }
        return report
    }

    nonisolated static func taskReport(multiple: Bool = false, empty: Bool = false) -> TaskCostReport {
        let rows = empty ? [] : (0..<(multiple ? 2 : 1)).map { index in
            ExecutionCostRow(
                executionId: "bedrock-run-\(index)", kind: "implementation",
                models: [modelID], status: "completed", measurement: measurement()
            )
        }
        var overall = empty ? CostMeasurement.empty : measurement()
        if multiple {
            overall.inputTokens = 4_000_000
            overall.outputTokens = 200_000
            overall.cacheCreationTokens = 800_000
            overall.cacheReadTokens = 20_000_000
            overall.totalTokens = 25_000_000
            overall.estimatedUsd = 6.20
            overall.runsMeasured = 2
            overall.runsTotal = 2
        }
        return TaskCostReport(
            workItemId: "bedrock-fixture", byExecution: rows,
            generatedAtEpochS: start, name: "Bedrock metered usage", overall: overall,
            firstRunCreatedAtEpochS: empty ? nil : start,
            lastRunCreatedAtEpochS: empty ? nil : start
        )
    }

    static func schedule(to path: String, after delay: TimeInterval, variant: String) {
        let isWork = variant.hasPrefix("work")
        let width: CGFloat = isWork ? 520 : 1380
        let height: CGFloat = variant == "work-error" ? 140 : (isWork ? 720 : (variant == "runs" ? 800 : 1200))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Bedrock Token Usage [isolated capture]"
        captureWindow.appearance = TokenUsageCapture.parseAppearance(from: CommandLine.arguments)
        let view: AnyView
        if isWork {
            let model = ChatViewModel(paths: BossEnginePaths.production())
            let report = taskReport(multiple: variant == "work-multiple", empty: variant == "work-empty")
            model.workItemCosts[report.workItemId] = WorkItemCostSessionState(
                report: variant == "work-error" ? nil : report,
                error: variant == "work-error" ? "Usage report unavailable" : nil
            )
            BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
            BossDefaults.store.set(true, forKey: WorkItemCostDetailsPreference.key)
            view = AnyView(WorkItemCostSection(model: model, workItemId: report.workItemId)
                .padding(14).frame(maxHeight: .infinity, alignment: .top).environmentObject(model))
        } else if variant == "runs" {
            let row = CostTopRow(
                executionId: "bedrock-run", runId: "bedrock-run", workItemId: "bedrock-fixture",
                cacheCreationTokens: 400_000, cacheReadTokens: 10_000_000, inputTokens: 2_000_000,
                kind: "chore_implementation", name: "Bedrock metered usage", outputTokens: 100_000,
                status: "completed", totalTokens: 12_500_000, driver: "bedrock",
                caveats: [UsageCaveat(code: "metered_usage", detail: "Amazon Bedrock metered token estimate; Ergo cache writes use 30-minute retention")],
                inputConvention: .net, estimatedUsd: 3.10, model: modelID
            )
            view = AnyView(TokenUsageTopRunsView(
                report: TopCostReport(rows: [row], excludedUnmeasuredCount: 0,
                    unmeasuredCoordinator: [], excludedUnmeasuredByKind: [],
                    generatedAtEpochS: start, limit: 100, pricingGaps: [], sinceEpochS: start,
                    truncated: false, untilEpochS: start + 86_400),
                loading: false, estimateUsd: true, connected: true, roots: [], spansCaptureBoundary: false,
                selectFirstOnLoad: true
            ))
        } else {
            var report = series(byModel: variant == "models", multiple: variant == "multiple" || variant == "models")
            if variant == "classes" {
                report.groupBy = nil
            }
            view = AnyView(TokenUsageOverTimeView(
                report: report, loading: false, estimateUsd: true, connected: true,
                requestedGroupBy: report.groupBy,
                initial: TokenUsageOverTimeInitial(tokensByClass: variant == "classes",
                    hover: TokenUsageHover(bucketIndex: 0, card: .usd))
            ))
        }
        captureWindow.contentView = NSHostingView(rootView: view.frame(width: width, height: height)
            .background(Color(nsColor: .windowBackgroundColor)))
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + delay + 1) {
            do {
                captureWindow.contentView?.layoutSubtreeIfNeeded()
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Bedrock usage capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
