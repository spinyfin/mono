import AppKit

/// Uses the exact controller opened by Boss > Settings, without ordering it onscreen.
@MainActor
enum BossSettingsCapture {
    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode && CommandLine.arguments.contains("--capture-settings")
    }

    static func schedule(delegate: AppDelegate, to path: String, after delay: TimeInterval) {
        guard BossEnginePaths.isIsolatedInstance else {
            fputs("settings capture requires an isolated socket\n", stderr)
            exit(1)
        }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.startIfNeeded()
        let controller = delegate.settingsWindow(chatModel: model)
        controller.tabs.selectedTabViewItemIndex = SettingsTab.allCases.firstIndex(of: .flags)!
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            guard let window = controller.window else { exit(1) }
            if let size = BossCaptureArgs.shared.captureSize { window.setContentSize(size) }
            model.refreshFeatureFlags()
            window.contentView?.layoutSubtreeIfNeeded()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                do {
                    guard window.styleMask.contains(.resizable) else {
                        throw BossWindowCapture.CaptureError.invalidArguments(["Settings lost resizable style"])
                    }
                    guard !model.featureFlags.isEmpty else {
                        throw BossWindowCapture.CaptureError.invalidArguments(["isolated engine returned no feature flags"])
                    }
                    print("Settings flags=\(model.featureFlags.count) content=\(window.contentLayoutRect.size) resizable=true visible=\(window.isVisible)")
                    try BossWindowCapture.captureWindow(window, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("settings capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }
}
