import SwiftUI

/// Engine Settings' Driver Traffic and Driver Quota sections, fed the wire
/// shape of `driver_traffic_split_result` for each Bedrock concurrency state.
/// The payload goes through the production decoder, so a render shows what the
/// app would show for those bytes.
@MainActor
enum BedrockConcurrencyComponentScene {
    static let defaultSize = CGSize(width: 700, height: 1060)

    static let supportedStates = [
        "idle",
        "at-limit",
        "throttled",
        "adaptive-off",
        "cap-disabled",
    ]

    static let scene = ComponentCaptureScene(
        name: "bedrock-concurrency",
        summary: "Engine Settings Driver Traffic and Driver Quota with Bedrock concurrency",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            AnyView(makeView(state: context.state ?? "idle", size: context.size))
        }
    )

    private static let split: [String: Any] = ["grok": 0, "claude": 50, "codex": 40, "agy": 0, "bedrock": 10]

    static func payload(state: String, now: Int) -> [String: Any] {
        var payload: [String: Any] = ["effective": split]
        var limit: [String: Any] = [
            "limit": 1, "max_limit": 1, "occupancy": 0, "adaptive_enabled": true,
        ]
        switch state {
        case "at-limit":
            limit["occupancy"] = 1
        case "throttled":
            limit["max_limit"] = 3
            limit["occupancy"] = 2
            limit["last_signal_epoch_s"] = now - 1800
            limit["last_signal"] = "DriverThrottlingStorm: 6 of 8 Bedrock requests returned HTTP 429"
        case "adaptive-off":
            limit["max_limit"] = 3
            limit["adaptive_enabled"] = false
        case "cap-disabled":
            return payload
        default:
            break
        }
        payload["bedrock_concurrency"] = limit
        return payload
    }

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.driverTrafficSplit = DriverTrafficSplit.decode(split) ?? model.driverTrafficSplit
        model.driverEffectiveRouting = DriverEffectiveRouting.decode(
            from: payload(state: state, now: Int(Date().timeIntervalSince1970))
        )
        return Form {
            Section("Driver Traffic") {
                DriverTrafficSplitRow()
            }
            DriverQuotaSection()
        }
        .formStyle(.grouped)
        .environmentObject(model)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
