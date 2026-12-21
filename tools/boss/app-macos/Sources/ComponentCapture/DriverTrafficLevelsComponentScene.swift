import SwiftUI

/// Engine Settings Driver Traffic levels control: Off / A little / Normal / A lot.
@MainActor
enum DriverTrafficLevelsComponentScene {
    static let defaultSize = CGSize(width: 780, height: 560)

    static let supportedStates = [
        "steppers",
        "steppers-custom",
        "levels",
        "hover",
        "custom",
        "last-on",
        "claude-agy3p",
    ]

    static let scene = ComponentCaptureScene(
        name: "driver-traffic-levels",
        summary: "Engine Settings Driver Traffic levels and the previous steppers",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            AnyView(makeView(state: context.state ?? "levels", size: context.size))
        }
    )

    static let exampleSplit = DriverTrafficSplit(
        grok: 60, claude: 0, codex: 5, agy: 15, agy3p: 15, kiro: 0, bedrock: 5
    )
    static let exampleLevels = DriverTrafficLevels(
        claude: .off, codex: .aLittle, grok: .aLot, agy: .normal,
        agy3p: .normal, kiro: .off, bedrock: .aLittle
    )
    static let customSplit = DriverTrafficSplit(
        grok: 65, claude: 0, codex: 5, agy: 15, agy3p: 15, kiro: 0, bedrock: 0
    )
    static let customLevels = DriverTrafficLevels(
        claude: .off, codex: .aLittle, grok: .aLot, agy: .normal,
        agy3p: .normal, kiro: .off, bedrock: .off
    )
    static let hoverSplit = DriverTrafficSplit(
        grok: 28, claude: 0, codex: 9, agy: 27, agy3p: 27, kiro: 0, bedrock: 9
    )
    static let hoverLevels = DriverTrafficLevels(
        claude: .off, codex: .aLittle, grok: .normal, agy: .normal,
        agy3p: .normal, kiro: .off, bedrock: .aLittle
    )
    static let lastOnSplit = DriverTrafficSplit(grok: 100, claude: 0, codex: 0, agy: 0)
    static let lastOnLevels = DriverTrafficLevels(
        claude: .off, codex: .off, grok: .aLot, agy: .off,
        agy3p: .off, kiro: .off, bedrock: .off
    )
    static let claudeAgy3pSplit = DriverTrafficSplit(
        grok: 40, claude: 30, codex: 0, agy: 0, agy3p: 30, kiro: 0, bedrock: 0
    )
    static let claudeAgy3pLevels = DriverTrafficLevels(
        claude: .normal, codex: .off, grok: .aLot, agy: .off,
        agy3p: .normal, kiro: .off, bedrock: .off
    )
    /// Typical live snapshot: configured shares plus an effective split that
    /// redistributes excluded Bedrock, so each row shows the effective label.
    static let exampleRouting = DriverEffectiveRouting(
        effective: DriverTrafficSplit(
            grok: 63, claude: 0, codex: 5, agy: 16, agy3p: 16, kiro: 0, bedrock: 0
        ),
        exclusions: ["bedrock"],
        allUnavailable: false
    )

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.featureFlags = [
            FeatureFlag(
                name: "driver_traffic_levels",
                description: "",
                category: "dispatch",
                defaultEnabled: true,
                enabled: state.hasPrefix("steppers") ? false : true,
                capabilityPresent: true
            ),
        ]
        switch state {
        case "steppers":
            model.driverTrafficSplit = exampleSplit
        case "steppers-custom":
            model.driverTrafficSplit = customSplit
        case "hover":
            model.driverTrafficSplit = exampleSplit
            model.driverTrafficLevels = DriverTrafficLevelsStatus(
                custom: false, lastOn: nil, levels: exampleLevels, preview: false
            )
            model.driverTrafficLevelsKnown = true
            model.driverTrafficPreviewSplit = hoverSplit
            model.driverTrafficPreviewLevels = DriverTrafficLevelsStatus(
                custom: false, lastOn: nil, levels: hoverLevels, preview: true
            )
        case "custom":
            model.driverTrafficSplit = customSplit
            model.driverTrafficLevels = DriverTrafficLevelsStatus(
                custom: true, lastOn: nil, levels: customLevels, preview: false
            )
            model.driverTrafficLevelsKnown = true
        case "last-on":
            model.driverTrafficSplit = lastOnSplit
            model.driverTrafficLevels = DriverTrafficLevelsStatus(
                custom: false, lastOn: "grok", levels: lastOnLevels, preview: false
            )
            model.driverTrafficLevelsKnown = true
        case "claude-agy3p":
            model.driverTrafficSplit = claudeAgy3pSplit
            model.driverTrafficLevels = DriverTrafficLevelsStatus(
                custom: false, lastOn: nil, levels: claudeAgy3pLevels, preview: false
            )
            model.driverTrafficLevelsKnown = true
        default:
            model.driverTrafficSplit = exampleSplit
            model.driverTrafficLevels = DriverTrafficLevelsStatus(
                custom: false, lastOn: nil, levels: exampleLevels, preview: false
            )
            model.driverTrafficLevelsKnown = true
            model.driverEffectiveRouting = exampleRouting
        }
        return Form {
            Section("Driver Traffic") {
                if model.isDriverTrafficLevelsEnabled {
                    DriverTrafficLevelsControl()
                } else {
                    DriverTrafficSplitRow()
                }
            }
        }
        .formStyle(.grouped)
        .environmentObject(model)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
