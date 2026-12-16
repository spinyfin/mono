import SwiftUI

/// Renders the real Settings `CurrentConditionsSection` with driver credit
/// conditions shaped like the ones the engine reports.
@MainActor
enum ConditionsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "conditions",
        summary: "Settings current conditions: driver credit state",
        defaultSize: CGSize(width: 880, height: 480),
        states: ["claude-credits", "agy-credits"],
        makeView: { context in
            AnyView(Form {
                CurrentConditionsSection(conditions: [condition(state: context.state)], enabled: true)
            }
            .formStyle(.grouped)
            .frame(width: context.size.width, height: context.size.height))
        }
    )

    private static func condition(state: String?) -> EngineCondition {
        let isAgy = state == "agy-credits"
        let evidence = isAgy
            ? "AI Credit Overages: enabled; Available AI Credits: 20000. "
                + "AI credits available after subscription quota; dispatch remains available."
            : "Usage credits enabled; $2210.05 USD monthly headroom remaining; provider confirms credits can pay. "
                + "Usage credits available after subscription quota; dispatch remains available."
        return EngineCondition(
            kind: "driver_credit_state",
            scopeKind: "driver",
            scopeTarget: isAgy ? "agy" : "claude",
            sinceEpochS: 1_797_267_600,
            lastSeenEpochS: 1_797_267_600,
            evidence: evidence,
            recommendedHandling: "Informational credit observation. Actual provider refusals remain authoritative; "
                + "do not force-retry held runs."
        )
    }
}
