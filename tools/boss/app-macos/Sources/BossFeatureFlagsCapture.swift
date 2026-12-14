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
        model.featureFlagExperiments = [ExperimentListEntry(key: "ci_fix_standard_tier", state: "split", lane: "worker_prompt")]
        let cleanupState = ProcessInfo.processInfo.arguments.first {
            $0.hasPrefix("--capture-flag-cleanup=")
        }.map { String($0.dropFirst("--capture-flag-cleanup=".count)) }
        if let cleanupState {
            model.engineSettings = [EngineSetting(
                key: "coordinator.direct_developer_mode", description: "",
                defaultEnabled: false, enabled: cleanupState != "normal"
            )]
            model.featureFlagExperiments = [
                ExperimentListEntry(key: "ci_fix_standard_tier", state: "split"),
            ]
            if cleanupState != "rows" && cleanupState != "normal" {
                model.flagCleanupResponses["ci_fix_standard_tier"] = FlagCleanupPreview(
                    name: "ci_fix_standard_tier",
                    currentState: cleanupState == "split" ? "Split between ON and OFF groups" : "OFF",
                    suggestedEnabled: cleanupState == "split" ? nil : false,
                    taskID: cleanupState == "existing" ? "cleanup-chore" : nil,
                    productID: "boss"
                )
            }
        }
        if let status = ProcessInfo.processInfo.arguments.first(where: { $0.hasPrefix("--capture-experiment-status=") }) {
            let waiting = status.hasSuffix("waiting")
            model.featureFlags = model.featureFlags.map { flag in
                guard flag.name == "ci_fix_standard_tier" || (waiting && flag.name == "token_experiments") else { return flag }
                return FeatureFlag(
                    name: flag.name,
                    description: flag.description,
                    category: flag.category,
                    defaultEnabled: flag.defaultEnabled,
                    enabled: flag.name == "ci_fix_standard_tier",
                    capabilityPresent: flag.capabilityPresent,
                    stateSinceEpochS: flag.stateSinceEpochS,
                    stateSinceExact: flag.stateSinceExact
                )
            }
            model.featureFlagExperiments = [ExperimentListEntry(
                key: "ci_fix_standard_tier", state: waiting ? "off" : "held", lane: "worker_prompt",
                heldBy: waiting ? nil : "blocking_waits"
            )]
        }
        let unfiltered = ProcessInfo.processInfo.arguments.contains("--capture-flag-query=all")
        let query = unfiltered ? FeatureFlagFilter.Query() : FeatureFlagFilter.Query(text: "ci fix")
        let matched = FeatureFlagFilter.matching(model.featureFlags, query: FeatureFlagFilter.Query(text: "ci fix"))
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
        let content = Group {
            if let cleanupState, cleanupState != "rows" && cleanupState != "normal" {
                FlagCleanupDialog(name: "ci_fix_standard_tier", refreshOnAppear: false)
            } else {
                FeatureFlagsViewer(initialQuery: query, refreshOnAppear: false, referenceDate: fixtureReferenceDate)
            }
        }
        captureWindow.contentView = NSHostingView(
            rootView: content.environmentObject(model).frame(width: 640, height: 720)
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

    /// Fixed reference instant (`2026-12-14T18:00:00Z`) so fixture durations
    /// and local-date labels render deterministically across captures.
    static let fixtureReferenceEpochS: Int64 = 1_797_271_200
    static let fixtureReferenceDate = Date(timeIntervalSince1970: TimeInterval(fixtureReferenceEpochS))

    static let fixtureFlags: [FeatureFlag] = [
        FeatureFlag(
            name: "detect_pr_cold_fallback",
            description: "Cold-path PR detection fallback used when the hot path cannot bind a sibling pull request.",
            category: "completion",
            defaultEnabled: true,
            enabled: false,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 3 * 3_600,
            stateSinceExact: true
        ),
        FeatureFlag(
            name: "editorial_controls",
            description: "Operator editorial controls on the work board and review guide.",
            category: "ui",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 12 * 86_400,
            stateSinceExact: false
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier",
            description: "CI-fix workers launch on the standard model tier instead of the cheap default.",
            category: "experiments",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 12 * 86_400,
            stateSinceExact: false
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier_ab_split",
            description: "Split companion for ci_fix_standard_tier. Off treats every eligible family.",
            category: "experiments",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 12 * 86_400,
            stateSinceExact: false
        ),
        FeatureFlag(
            name: "token_experiments",
            description: "Master switch for token-consumption experiments.",
            category: "experiments",
            defaultEnabled: false,
            enabled: true,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 12 * 86_400,
            stateSinceExact: true
        ),
        FeatureFlag(
            name: "run_budget_alarm",
            description: "File an attention item when a live run passes the token or round envelope.",
            category: "cost",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 5 * 86_400,
            stateSinceExact: true
        ),
        FeatureFlag(
            name: "coordinator_native_chat",
            description: "Native coordinator chat panel instead of the terminal transcript.",
            category: "ui",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 12 * 86_400,
            stateSinceExact: false
        ),
        FeatureFlag(
            name: "blocking_waits",
            description: "Hold later worker-prompt experiments while this treatment is on.",
            category: "experiments",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil,
            stateSinceEpochS: fixtureReferenceEpochS - 45 * 60,
            stateSinceExact: true
        ),
    ]
}
