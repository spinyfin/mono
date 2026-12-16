import SwiftUI

@MainActor
enum FriendlyDatesComponentScene {
    static let scene = ComponentCaptureScene(
        name: "friendly-dates",
        summary: "Board parking, stop notices and background agent dates",
        defaultSize: CGSize(width: 700, height: 430),
        states: ["populated"],
        makeView: { _ in
            let now = Date()
            let earlier = now.addingTimeInterval(-7200)
            let stamp = String(Int(earlier.timeIntervalSince1970))
            return AnyView(VStack(alignment: .leading, spacing: 24) {
                ParkedChip(presentation: .make(
                    parkedAt: stamp, reason: "Waiting for design review", viaProject: false,
                    finishingCurrentRun: false, now: now
                ))
                WorkAutoStopBanner(notice: AutoStopNotice(
                    auditId: 1, reasonCode: "dispatch_failed", detail: nil,
                    changedAt: stamp, autostartDisabled: true, executionAbandoned: false
                ), onAcknowledge: {})
                CoordinatorChatBackgroundAgentRowView(entry: .init(
                    id: "date-fixture", name: "Review background findings", status: .running,
                    launchMode: .unknown, startedTsMs: UInt64(earlier.timeIntervalSince1970 * 1000),
                    endedTsMs: nil, durationMs: nil, latestActivity: "Reading findings"
                ), now: now, isDimmed: false)
            }.padding(24).frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading))
        }
    )
}
