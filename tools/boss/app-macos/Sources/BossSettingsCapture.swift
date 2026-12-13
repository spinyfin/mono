import AppKit

/// Uses the exact controller opened by Boss > Settings, without ordering it onscreen.
@MainActor
enum BossSettingsCapture {
    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode && CommandLine.arguments.contains("--capture-settings")
    }

    /// `--capture-bedrock-state=empty|present|absent|unknown` seeds the
    /// Amazon Bedrock Settings section for quiet screenshots. The stored
    /// token is a dummy file-backend value, never a real credential, and
    /// is never shown in the UI after save.
    nonisolated static func parseBedrockState(from arguments: [String]) -> String? {
        var i = 1
        while i < arguments.count {
            let arg = arguments[i]
            if arg == "--capture-bedrock-state", i + 1 < arguments.count {
                return arguments[i + 1]
            }
            if arg.hasPrefix("--capture-bedrock-state=") {
                return String(arg.dropFirst("--capture-bedrock-state=".count))
            }
            i += 1
        }
        return nil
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
        seedBedrockCaptureState(on: model)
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
                // Re-apply after refreshEngineHealth so an isolated capture
                // without a live engine keeps the fixture presence bit.
                seedBedrockCaptureState(on: model)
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

    /// Point the Bedrock file backend at a temp path and optionally write
    /// a dummy token so the Settings section can render stored vs empty
    /// without touching the user's real secret store.
    private static func seedBedrockCaptureState(on model: ChatViewModel) {
        guard let state = parseBedrockState(from: CommandLine.arguments) else { return }
        let path = NSTemporaryDirectory() + "boss-capture-bedrock-token-\(UUID().uuidString)"
        setenv(APIKeyStore.bedrockFileOverrideEnvVar, path, 1)
        try? FileManager.default.removeItem(atPath: path)
        switch state {
        case "present":
            try? APIKeyStore.saveBedrockBearerToken("test-token-not-real")
            model.engineBedrockTokenPresent = true
        case "absent":
            try? APIKeyStore.saveBedrockBearerToken("test-token-not-real")
            model.engineBedrockTokenPresent = false
        case "unknown":
            model.engineBedrockTokenPresent = nil
        default:
            // empty: no stored token, engine reports absent
            model.engineBedrockTokenPresent = false
        }
    }
}
