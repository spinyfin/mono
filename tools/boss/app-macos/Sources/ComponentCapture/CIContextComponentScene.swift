import SwiftUI

/// CI context surfaces with engine-shaped fixtures: condition prose that
/// carries RFC 3339 instants (health window row and owner banner), a card with
/// more infrastructure failures than it has lines for, the health window's driver
/// quota readings, and the Settings worker-cap overrides.
@MainActor
enum CIContextComponentScene {
    static let scene = ComponentCaptureScene(
        name: "ci-context",
        summary: "CI stall prose, card infrastructure overflow, and health quota readings",
        defaultSize: CGSize(width: 880, height: 360),
        states: ["condition", "banner", "card-overflow", "health-quota", "worker-caps"],
        makeView: { context in
            let content: AnyView
            switch context.state {
            case "banner":
                content = AnyView(EngineHealthBanner(
                    issues: [], onUnpauseDispatch: {}, conditions: [stall], initiallyExpanded: true))
            case "card-overflow":
                content = AnyView(WorkBoardCardCIInfraRow(classifications: classifications)
                    .frame(width: 300).padding())
            case "health-quota":
                content = AnyView(Form { DriverQuotaSection() }
                    .formStyle(.grouped)
                    .environmentObject(quotaModel()))
            case "worker-caps":
                content = AnyView(Form { DriverWorkerCapSection() }
                    .formStyle(.grouped)
                    .environmentObject(quotaModel()))
            default:
                content = AnyView(Form {
                    Section("Current conditions") {
                        OperationalConditionRow(condition: stall, detailsExpanded: true)
                    }
                }
                .formStyle(.grouped))
            }
            return AnyView(content.frame(
                width: context.size.width, height: context.size.height, alignment: .top))
        }
    )

    private static let stall = EngineCondition(
        kind: "ci_stalled", scopeKind: "fleet", scopeTarget: "ci",
        sinceEpochS: 1_797_267_600, lastSeenEpochS: 1_797_267_600,
        evidence: "3 PRs with pending required checks; no check or job state change since 2026-12-14T17:00:00Z.",
        recommendedHandling: "Check the CI provider and runners; last retry at 2026-12-14T16:30:00Z.",
        ownerActionRequired: true,
        handlingSummary: "Check the CI provider and runners",
        coordinatorExplanation: "Queue has not moved since 2026-12-14T17:00:00Z.")

    private static var classifications: [WorkCiFailureClassification] {
        [("job-1", "bazel-test"), ("job-2", "bazel-test"), ("job-3", "mac-app-build"), ("job-4", "checks")]
            .map { job, check in
                WorkCiFailureClassification(
                    id: job, checkName: check, jobId: job, host: "linux-1", verdict: "infra",
                    decision: "pending_retry", sameHostRetry: false)
            }
    }

    private static func quotaModel() -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.driverEffectiveRouting.pacing = [
            DriverPacingStatus(
                driver: "claude", cap: 6, activeWorkers: 4, overrideMode: .cap(maxWorkers: 6),
                reason: "Capped by owner override"),
        ]
        return model
    }
}
