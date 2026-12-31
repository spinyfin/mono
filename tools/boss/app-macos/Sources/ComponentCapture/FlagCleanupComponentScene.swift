import SwiftUI

/// The flag cleanup dialog's states, plus the Feature Flags pane that
/// confirms a filed cleanup task once the dialog has dismissed itself.
@MainActor
enum FlagCleanupComponentScene {
    private static let flag = "ci_fix_standard_tier"

    static let scene = ComponentCaptureScene(
        name: "flag-cleanup",
        summary: "Flag cleanup dialog states and the filed confirmation in Feature Flags",
        defaultSize: CGSize(width: 480, height: 260),
        states: ["filing", "failed", "filed", "existing", "all-flags"],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "filing", size: context.size))
        }
    )

    private static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engineSettings = [EngineSetting(
            key: "coordinator.direct_developer_mode", description: "",
            defaultEnabled: false, enabled: true
        )]
        let filed = state == "filed" || state == "existing"
        let preview = FlagCleanupPreview(
            name: flag, currentState: "OFF", suggestedEnabled: false,
            taskID: filed ? "cleanup-chore" : nil, productID: "boss"
        )
        model.flagCleanupResponses[flag] = preview
        return Group {
            if state == "filed" || state == "all-flags" {
                model.featureFlags = BossFeatureFlagsCapture.fixtureFlags
                model.flagCleanupFiledNotice = state == "filed" ? preview : nil
                return AnyView(FeatureFlagsViewer(
                    initialQuery: state == "all-flags" ? FeatureFlagFilter.Query() : FeatureFlagFilter.Query(text: "ci fix"),
                    refreshOnAppear: false,
                    referenceDate: BossFeatureFlagsCapture.fixtureReferenceDate
                ))
            }
            return AnyView(FlagCleanupDialog(
                name: flag,
                refreshOnAppear: false,
                initialSubmission: state == "filing" ? preview : nil,
                initialError: state == "failed" ? "The flag state changed. Open Clean up again to review its current state." : nil
            ))
        }
        .environmentObject(model)
        .environmentObject(FeatureFlagsStore(model: model))
        .frame(width: size.width, height: size.height, alignment: .top)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
