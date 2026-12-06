import AppKit
import SwiftUI

/// Quiet Feature Flags pane fixture: `--capture-reveal-state=feature-flags-filter
/// --capture-to`. Seeds a handful of engine flags and applies the `"ci fix"`
/// text filter so the search field, match count, and filtered cards are
/// visible without a live engine snapshot.
@MainActor
enum BossFeatureFlagsCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.featureFlags = fixtureFlags
        let query = FeatureFlagFilter.Query(text: "ci fix")
        let matched = FeatureFlagFilter.matching(model.featureFlags, query: query)
        precondition(matched.map(\.name) == [
            "ci_fix_standard_tier",
            "ci_fix_standard_tier_ab_split",
        ])
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 720),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(
            rootView: FeatureFlagsViewer(initialQuery: query, refreshOnAppear: false)
                .environmentObject(model)
                .frame(width: 640, height: 720)
        )
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + max(BossCaptureArgs.shared.captureAfter, 0.6)) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("feature-flags capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    static let fixtureFlags: [FeatureFlag] = [
        FeatureFlag(
            name: "detect_pr_cold_fallback",
            description: "Cold-path PR detection fallback used when the hot path cannot bind a sibling pull request.",
            category: "completion",
            defaultEnabled: true,
            enabled: false,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "editorial_controls",
            description: "Operator editorial controls on the work board and review guide.",
            category: "ui",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier",
            description: "CI-fix workers launch on the standard model tier instead of the cheap default.",
            category: "experiments",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier_ab_split",
            description: "Split companion for ci_fix_standard_tier. Off treats every eligible family.",
            category: "experiments",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "token_experiments",
            description: "Master switch for token-consumption experiments.",
            category: "experiments",
            defaultEnabled: false,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "run_budget_alarm",
            description: "File an attention item when a live run passes the token or round envelope.",
            category: "cost",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "coordinator_native_chat",
            description: "Native coordinator chat panel instead of the terminal transcript.",
            category: "ui",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "blocking_waits",
            description: "Hold later worker-prompt experiments while this treatment is on.",
            category: "experiments",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil
        ),
    ]
}
