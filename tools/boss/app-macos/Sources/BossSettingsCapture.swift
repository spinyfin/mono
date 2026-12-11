import AppKit

/// Uses the exact controller opened by Boss > Settings, without ordering it onscreen.
@MainActor
enum BossSettingsCapture {
    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode && CommandLine.arguments.contains("--capture-settings")
    }

    /// `--capture-settings-tab=engine` (or `Workers`, …) selects the pane.
    /// Default remains Feature Flags so existing captures stay put.
    nonisolated static func parseTab(from arguments: [String]) -> SettingsTab? {
        var i = 1
        while i < arguments.count {
            let arg = arguments[i]
            let value: String?
            if arg == "--capture-settings-tab", i + 1 < arguments.count {
                value = arguments[i + 1]
            } else if arg.hasPrefix("--capture-settings-tab=") {
                value = String(arg.dropFirst("--capture-settings-tab=".count))
            } else {
                value = nil
            }
            if let value {
                let needle = value.lowercased()
                return SettingsTab.allCases.first {
                    $0.rawValue.lowercased() == needle || String(describing: $0).lowercased() == needle
                }
            }
            i += 1
        }
        return nil
    }

    static func schedule(delegate: AppDelegate, to path: String, after delay: TimeInterval) {
        guard BossEnginePaths.isIsolatedInstance else {
            fputs("settings capture requires an isolated socket\n", stderr)
            exit(1)
        }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.startIfNeeded()
        let controller = delegate.settingsWindow(chatModel: model)
        let tab = parseTab(from: CommandLine.arguments) ?? .flags
        controller.tabs.selectedTabViewItemIndex = SettingsTab.allCases.firstIndex(of: tab)!
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            guard let window = controller.window else { exit(1) }
            if let size = BossCaptureArgs.shared.captureSize { window.setContentSize(size) }
            if tab == .flags {
                model.refreshFeatureFlags()
            } else if tab == .engine {
                model.refreshDriverTrafficSplit()
                model.refreshReviewDrivers()
                // Seed a split with five funded shares so the capture shows the new row
                // and its colour; live installs stay at the engine default
                // of 0% until the share is funded.
                model.driverTrafficSplit = DriverTrafficSplit(
                    grok: 10, claude: 40, codex: 20, agy: 10, agy3p: 20
                )
            }
            window.contentView?.layoutSubtreeIfNeeded()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                do {
                    guard window.styleMask.contains(.resizable) else {
                        throw BossWindowCapture.CaptureError.invalidArguments(["Settings lost resizable style"])
                    }
                    if tab == .flags, model.featureFlags.isEmpty {
                        throw BossWindowCapture.CaptureError.invalidArguments(["isolated engine returned no feature flags"])
                    }
                    print("Settings tab=\(tab.rawValue) flags=\(model.featureFlags.count) reviewDrivers=\(model.reviewDrivers.drivers.joined(separator: ",")) eligible=\(model.eligibleReviewDrivers.joined(separator: ",")) content=\(window.contentLayoutRect.size) resizable=true visible=\(window.isVisible)")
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
