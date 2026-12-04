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
            Form { DriverQuotaSection() }.formStyle(.grouped).environmentObject(model)
                .frame(width: 640, height: 760))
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
        let windows = [
            limit("gemini-weekly", group: "Gemini Models", used: 26.3, minutes: 10080, reset: now + 604800),
            limit("gemini-5h", group: "Gemini Models", used: 100, minutes: 300, reset: now + 6662),
            limit("3p-weekly", group: "Claude and GPT models", used: 0, minutes: 10080, reset: now + 604800),
            limit("3p-5h", group: "Claude and GPT models", used: 0, minutes: 300, reset: now + 18000),
        ]
        let pacing = [
            DriverPacingStatus(
                driver: "agy",
                cap: 0,
                activeWorkers: 0,
                reason: "Gemini Models: 5h projected at 100.0% (>= 95% ceiling); holding new workers until reset",
                groups: [
                    DriverModelGroupPacing(
                        id: "gemini-5h",
                        label: "5h",
                        modelGroup: "Gemini Models",
                        windowMinutes: 300,
                        remainingBps: 0,
                        remainingSecs: 6662,
                        resetsAtEpochS: now + 6662,
                        resumeAtEpochS: now + 6662,
                        activeWorkers: 0,
                        cap: 0,
                        burnBpsPerWorkerHour: 815,
                        reason: "Gemini Models: 5h projected at 100.0% (>= 95% ceiling); holding new workers until reset"
                    ),
                ],
                tokensPerWorkerHour: 28_780,
                requestsPerWorkerHourTenths: 30,
                measuredRuns: 4
            ),
            DriverPacingStatus(
                driver: "claude",
                cap: 2,
                activeWorkers: 1,
                reason: "62.0% of Current session left over 3h00m (8.15%/worker-h prior -> cap 2)",
                tokensPerWorkerHour: 325_201,
                requestsPerWorkerHourTenths: 133,
                measuredRuns: 15
            ),
            DriverPacingStatus(
                driver: "codex",
                cap: 4,
                activeWorkers: 2,
                overrideMode: .cap(maxWorkers: 4),
                reason: "Concurrency capped at 4 workers by override",
                tokensPerWorkerHour: 128_550,
                requestsPerWorkerHourTenths: 180,
                measuredRuns: 6
            ),
            DriverPacingStatus(
                driver: "grok",
                cap: nil,
                activeWorkers: 0,
                reason: "Uncapped: provider reports no short-window quota",
                tokensPerWorkerHour: 27_177,
                requestsPerWorkerHourTenths: 20,
                measuredRuns: 2
            ),
        ]
        return DriverQuotaSnapshot(entries: [
            DriverQuotaEntry(driver: "agy", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 26.3, window: .weekly, resetsAtEpochS: now + 604800,
                source: "agy --print /usage", windows: windows
            ))),
        ], generatedAtEpochS: now, pendingDrivers: ["claude", "codex", "grok"], pacing: pacing)
    }

    private static func limit(_ id: String, group: String, used: Double, minutes: Int, reset: Int) -> DriverQuotaLimit {
        DriverQuotaLimit(id: id, label: minutes == 300 ? "5h" : "weekly",
            modelGroup: group, appliesToDispatch: id.hasPrefix("gemini-"),
            reading: DriverQuotaReading(usedPercent: used,
                window: minutes == 10080 ? .weekly : .other(minutes: minutes),
                resetsAtEpochS: reset, source: "agy --print /usage"))
    }
}
