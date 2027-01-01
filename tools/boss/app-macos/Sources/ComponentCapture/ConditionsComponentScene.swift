import SwiftUI

/// Renders the real Settings `CurrentConditionsSection` with driver credit
/// conditions shaped like the ones the engine reports.
@MainActor
enum ConditionsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "conditions",
        summary: "Settings current conditions: driver credit state",
        defaultSize: CGSize(width: 880, height: 480),
        states: ["empty", "claude-credits", "agy-credits", "codex-credits", "codex-exhausted", "openrouter-budget"],
        makeView: { context in
            AnyView(Form {
                if context.state?.hasPrefix("codex") == true {
                    codexQuotaRow(funded: context.state == "codex-credits")
                }
                CurrentConditionsSection(
                    conditions: conditions(for: context.state))
            }
            .formStyle(.grouped)
            .frame(width: context.size.width, height: context.size.height))
        }
    )

    /// The Driver Quota row for a Codex plan at 100%, with and without credits.
    private static func codexQuotaRow(funded: Bool) -> DriverQuotaRow {
        let now = 1_797_267_600
        var reading = DriverQuotaReading(
            usedPercent: 100, window: .weekly, resetsAtEpochS: now + 360_000, source: "codex app-server")
        if funded {
            reading.displayOnlyReason = "Running on ChatGPT credits; plan quota does not pause dispatch."
            reading.credits = DriverCreditState(balance: 30091, codex: .init(unlimited: false, payable: true))
        }
        let entry = DriverQuotaEntry(driver: "codex", observedAtEpochS: now, outcome: .reading(reading))
        let dispatch = funded
            ? DriverDispatchStatus(
                driver: "codex", state: .runningOnCredits,
                explanation: "Running on ChatGPT credits; plan quota does not pause dispatch.",
                untilEpochS: nil)
            : DriverDispatchStatus(
                driver: "codex", state: .quotaHeld,
                explanation: "Paused: primary quota exhausted (100% used).",
                untilEpochS: now + 360_000)
        return DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: TimeInterval(now)), checking: false,
            dispatch: dispatch)
    }

    /// The weekly-limit conditions, with the engine's evidence sentences.
    private static var openRouterBudgetConditions: [EngineCondition] {
        [
            openRouterCondition(
                kind: "openrouter_budget_near_limit",
                evidence: "OpenRouter spend is at 92% of the weekly dollar limit ($9.20 / $10.00 in "
                    + "OpenRouter-reported usage; resets 2027-01-04T08:00:00Z).",
                handling: "OpenRouter is nearing its weekly dollar limit; in-flight runs finish and can overshoot it."),
            openRouterCondition(
                kind: "openrouter_budget_held",
                evidence: "OpenRouter weekly dollar limit reached ($10.42 / $10.00 in OpenRouter-reported usage; "
                    + "resets 2027-01-04T08:00:00Z).",
                handling: "New OpenRouter launches are stopped across pins, retries and resumes."),
        ]
    }

    private static func openRouterCondition(kind: String, evidence: String, handling: String) -> EngineCondition {
        EngineCondition(
            kind: kind, scopeKind: "driver", scopeTarget: "openrouter",
            sinceEpochS: 1_797_267_600, lastSeenEpochS: 1_797_267_600,
            evidence: evidence, recommendedHandling: handling)
    }

    private static func conditions(for state: String?) -> [EngineCondition] {
        if state == "empty" { return [] }
        if state == "openrouter-budget" { return openRouterBudgetConditions }
        return [condition(state: state)]
    }

    private static func condition(state: String?) -> EngineCondition {
        if state == "codex-exhausted" {
            return EngineCondition(
                kind: "driver_quota_exhausted", scopeKind: "driver", scopeTarget: "codex",
                sinceEpochS: 1_797_267_600, lastSeenEpochS: 1_797_267_600,
                evidence: "codex: primary quota exhausted (100% used).",
                recommendedHandling: "Wait for the plan window to reset.")
        }
        let isCodex = state == "codex-credits"
        let isAgy = state == "agy-credits"
        let evidence = isCodex
            ? "ChatGPT credits: 30091 remaining; provider reports credits can pay. "
                + "Running on ChatGPT credits; subscription exhaustion does not hold dispatch."
            : isAgy
            ? "AI Credit Overages: enabled; Available AI Credits: 20000. "
                + "AI credits available after subscription quota; dispatch remains available."
            : "Usage credits enabled; $2210.05 USD monthly headroom remaining; provider confirms credits can pay. "
                + "Usage credits available after subscription quota; dispatch remains available."
        return EngineCondition(
            kind: "driver_credit_state",
            scopeKind: "driver",
            scopeTarget: isCodex ? "codex" : isAgy ? "agy" : "claude",
            sinceEpochS: 1_797_267_600,
            lastSeenEpochS: 1_797_267_600,
            evidence: evidence,
            recommendedHandling: "Informational credit observation. Actual provider refusals remain authoritative; "
                + "do not force-retry held runs."
        )
    }
}
