import AppKit
import SwiftUI

/// An isolated rendering of the production ranking with representative missing usage.
@MainActor
enum TokenUsageTopRunsCapture {
    private static var window: NSWindow?

    static func schedule(to path: String, after delay: TimeInterval) {
        let arguments = CommandLine.arguments
        let count = arguments.firstIndex(of: "--capture-unmeasured")
            .flatMap { $0 + 1 < arguments.count ? Int(arguments[$0 + 1]) : nil } ?? 412
        let empty = arguments.contains("--capture-empty-ranking")
        let report = TopCostReport(
            rows: empty ? [] : [CostTopRow(
                executionId: "measured", runId: "measured", workItemId: "example",
                cacheCreationTokens: 1200, cacheReadTokens: 18000, inputTokens: 4200,
                kind: "chore_implementation", name: "Improve coordinator usage capture",
                outputTokens: 2600, status: "completed", totalTokens: 26000,
                driver: "claude", model: "claude-opus-4-6"
            )],
            excludedUnmeasuredCount: UInt32(max(0, count)),
            unmeasuredCoordinator: (0..<max(0, count)).map { index in
                CostUnmeasuredCoordinatorRow(
                    executionId: "bg_coord_sess_spawn:fixture-\(index)",
                    label: "Background coordinator session \(String(format: "%08x", index))",
                    status: "completed",
                    reason: arguments.contains("--capture-journal-unmeasured")
                        ? "Background coordinator launch has no established driver session; usage unknown"
                        : "Coordinator transcript not found in /example/.claude/projects/background-coordinator"
                )
            },
            excludedUnmeasuredByKind: count > 0 ? [UnmeasuredKindCount(kind: "bg_coordinator", count: UInt32(count))] : [],
            generatedAtEpochS: 1797033600, limit: 100, pricingGaps: [],
            sinceEpochS: 1796947200, truncated: false, untilEpochS: 1797033600
        )
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1180, height: 720),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: TokenUsageTopRunsView(
            report: report, loading: false, estimateUsd: false, connected: true,
            roots: [], spansCaptureBoundary: false,
            expandWarningsOnLoad: arguments.contains("--capture-expanded-warnings")
        ).frame(width: 1180, height: 720).clipped())
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("top runs capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
