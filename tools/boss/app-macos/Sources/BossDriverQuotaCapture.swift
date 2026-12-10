import AppKit
import SwiftUI

/// Quiet Settings quota fixture: healthy weekly allowance, exhausted five-hour window.
@MainActor
enum BossDriverQuotaCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = Int(Date().timeIntervalSince1970)
        model.driverQuota = snapshot(now: now)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 760),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView:
            Form { DriverQuotaSection() }.formStyle(.grouped).environmentObject(model))
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("driver quota capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    static func snapshot(now: Int) -> DriverQuotaSnapshot {
        let gemini = [
            limit("gemini-weekly", group: "Gemini Models", used: 26.3, minutes: 10080, reset: now + 604800),
            limit("gemini-5h", group: "Gemini Models", used: 100, minutes: 300, reset: now + 6662),
        ]
        let thirdParty = [
            limit("3p-weekly", group: "Claude and GPT models", used: 0, minutes: 10080, reset: now + 604800),
            limit("3p-5h", group: "Claude and GPT models", used: 0, minutes: 300, reset: now + 18000),
        ]
        return DriverQuotaSnapshot(entries: [
            DriverQuotaEntry(driver: "agy", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 26.3, window: .weekly, resetsAtEpochS: now + 604800,
                source: "agy --print /usage", windows: gemini
            ))),
            DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 0, window: .weekly, resetsAtEpochS: now + 604800,
                source: "agy --print /usage", windows: thirdParty
            ))),
            DriverQuotaEntry(driver: "kiro", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 0.2, window: .other(minutes: 0), resetsAtText: "2027-01-01",
                source: "kiro-cli chat --v2 --no-interactive /usage",
                windows: [DriverQuotaLimit(id: "plan-credits", label: "Plan credits (20.07 of 9326)",
                    appliesToDispatch: false, reading: DriverQuotaReading(usedPercent: 0.2,
                        window: .other(minutes: 0), resetsAtText: "2027-01-01",
                        source: "kiro-cli chat --v2 --no-interactive /usage"))],
                displayOnlyReason: "Plan credits only; trial and add-on credits may extend usage."
            ))),
        ], generatedAtEpochS: now, pendingDrivers: ["claude", "codex", "grok"])
    }

    private static func limit(_ id: String, group: String, used: Double, minutes: Int, reset: Int) -> DriverQuotaLimit {
        DriverQuotaLimit(id: id, label: minutes == 300 ? "5h" : "weekly",
            modelGroup: group, appliesToDispatch: true,
            reading: DriverQuotaReading(usedPercent: used,
                window: minutes == 10080 ? .weekly : .other(minutes: minutes),
                resetsAtEpochS: reset, source: "agy --print /usage"))
    }
}
