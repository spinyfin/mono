import SwiftUI

/// The health window quota row with Claude probe lifecycle outcomes plus
/// Antigravity at an exhausted weekly window with fresh and stale credit readings.
@MainActor
enum DriverQuotaComponentScene {
    static let scene = ComponentCaptureScene(
        name: "driver-quota",
        summary: "Claude timeout phases, recovered quota/credits, Antigravity credit holds, and engine dispatch holds",
        defaultSize: CGSize(width: 880, height: 260),
        states: [
            "timeout-before", "timeout-silent", "timeout-incomplete", "recovered", "credits-unreadable",
            "exhausted-credits", "stale-credits",
            "cli-admission", "pacing-held", "unknown-hold", "cap-zero-fallback",
        ],
        makeView: { context in
            let creditHold = context.state == "exhausted-credits" || context.state == "stale-credits"
            let now = creditHold
                ? Date(timeIntervalSince1970: 1_797_267_600)
                : Date()
            return AnyView(Form {
                Section("Driver Quota") {
                    row(state: context.state, now: now)
                }
            }
            .formStyle(.grouped)
            .frame(width: context.size.width, height: context.size.height))
        }
    )

    private static func row(state: String?, now: Date) -> DriverQuotaRow {
        if state == "exhausted-credits" || state == "stale-credits" {
            return antigravityCreditRow(stale: state == "stale-credits", now: now)
        }
        if let hold = holdRow(state: state, now: now) {
            return hold
        }
        let entry = DriverQuotaEntry(
            driver: "claude", observedAtEpochS: Int(now.timeIntervalSince1970),
            outcome: outcome(state: state, now: now))
        return DriverQuotaRow(entry: entry, now: now, checking: false,
            pacing: DriverPacingStatus(driver: "claude", cap: nil, activeWorkers: 19,
                reason: "No short-window quota reading"))
    }

    /// Antigravity (Claude/GPT) at 100% weekly with a positive credit balance.
    /// `stale` uses the engine's waiting-for-fresh-credits hold; fresh credits
    /// use running-on-credits, matching the projection dispatch uses.
    private static func antigravityCreditRow(stale: Bool, now: Date) -> DriverQuotaRow {
        let observed = Int(now.timeIntervalSince1970) - (stale ? 2000 : 0)
        let reset = Int(now.timeIntervalSince1970) + 360_000
        let windowReading = DriverQuotaReading(
            usedPercent: 100, window: .weekly, resetsAtEpochS: reset,
            source: "agy --print /usage")
        let reading = DriverQuotaReading(
            usedPercent: 100, window: .weekly, resetsAtEpochS: reset,
            source: "agy --print /usage",
            windows: [
                DriverQuotaLimit(
                    id: "3p-weekly", label: "weekly", modelGroup: "Claude and GPT models",
                    appliesToDispatch: true, reading: windowReading),
            ],
            credits: DriverCreditState(enabled: true, balance: 11_257))
        let entry = DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: observed, outcome: .reading(reading))
        let dispatch = DriverDispatchStatus(
            driver: "agy-3p",
            state: stale ? .waitingForFreshCredits : .runningOnCredits,
            explanation: stale
                ? "Waiting for a fresh credit check. The last credit reading is too old to rely on."
                : "Running on AI credits; subscription exhaustion does not hold dispatch.",
            untilEpochS: nil)
        return DriverQuotaRow(entry: entry, now: now, checking: false,
            pacing: DriverPacingStatus(driver: "agy-3p", cap: nil, activeWorkers: 2,
                reason: "No short-window quota reading"),
            dispatch: dispatch)
    }

    /// Engine-projected holds that the card must keep visible, plus the older-engine
    /// cap-0 fallback that still reads as paused when `dispatch` is absent.
    private static func holdRow(state: String?, now: Date) -> DriverQuotaRow? {
        let reset = Int(now.timeIntervalSince1970) + 3600
        let reading = DriverQuotaReading(
            usedPercent: 40, window: .weekly, resetsAtEpochS: reset, source: "claude -p /usage")
        let entry = DriverQuotaEntry(
            driver: "claude", observedAtEpochS: Int(now.timeIntervalSince1970), outcome: .reading(reading))
        switch state {
        case "cli-admission":
            return DriverQuotaRow(entry: entry, now: now, checking: false,
                dispatch: DriverDispatchStatus(
                    driver: "claude", state: .cliAdmission,
                    explanation: "CLI admission refused: observed CLI 2; only CLI 1 admitted.",
                    untilEpochS: nil))
        case "pacing-held":
            return DriverQuotaRow(entry: entry, now: now, checking: false,
                pacing: DriverPacingStatus(driver: "claude", cap: 0, activeWorkers: 0,
                    reason: "Short-window allowance has no capacity"),
                dispatch: DriverDispatchStatus(
                    driver: "claude", state: .pacingHeld,
                    explanation: "Paused: the short-window allowance has no capacity for new work.",
                    untilEpochS: reset))
        case "unknown-hold":
            return DriverQuotaRow(entry: entry, now: now, checking: false,
                dispatch: DriverDispatchStatus(
                    driver: "claude", state: .unknown,
                    explanation: "Held until the provider window resumes.",
                    untilEpochS: reset))
        case "cap-zero-fallback":
            return DriverQuotaRow(entry: entry, now: now, checking: false,
                pacing: DriverPacingStatus(driver: "claude", cap: 0, activeWorkers: 0,
                    reason: "Short-window allowance has no capacity"))
        default:
            return nil
        }
    }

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
