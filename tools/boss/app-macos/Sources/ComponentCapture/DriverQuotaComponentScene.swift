import SwiftUI

/// The Settings quota row with outcomes from the Claude probe lifecycle.
@MainActor
enum DriverQuotaComponentScene {
    static let scene = ComponentCaptureScene(
        name: "driver-quota",
        summary: "Claude timeout phases and recovered quota/credits",
        defaultSize: CGSize(width: 880, height: 260),
        states: ["timeout-before", "timeout-silent", "timeout-incomplete", "recovered", "credits-unreadable"],
        makeView: { context in
            let now = Date()
            let entry = DriverQuotaEntry(
                driver: "claude", observedAtEpochS: Int(now.timeIntervalSince1970),
                outcome: outcome(state: context.state, now: now))
            return AnyView(Form {
                Section("Driver Quota") {
                    DriverQuotaRow(entry: entry, now: now, checking: false,
                        pacing: DriverPacingStatus(driver: "claude", cap: nil, activeWorkers: 19,
                            reason: "No short-window quota reading"))
                }
            }
            .formStyle(.grouped)
            .frame(width: context.size.width, height: context.size.height))
        }
    )

    private static func outcome(state: String?, now: Date) -> DriverQuotaOutcome {
        switch state {
        case "recovered", "credits-unreadable":
            var reading = DriverQuotaReading(
                usedPercent: 47, window: .weekly,
                resetsAtEpochS: Int(now.timeIntervalSince1970) + 360_000,
                source: "claude -p /usage")
            reading.credits = state == "recovered"
                ? DriverCreditState(enabled: true, claude: .init(remainingUSDCents: 200_000, payable: true))
                : DriverCreditState(claude: .init())
            return .reading(reading)
        case "timeout-silent":
            return .unavailable(kind: .timeout,
                reason: "no answer within 25s: claude started but printed nothing")
        case "timeout-incomplete":
            return .unavailable(kind: .timeout,
                reason: "no answer within 25s: claude printed output but no complete answer")
        default:
            return .unavailable(kind: .timeout, reason: "no answer within 25s")
        }
    }
}
