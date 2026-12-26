import Foundation
import SwiftUI

/// Renders the real `EngineHealthBanner` alongside Settings' `DriverTrafficLevelsControl`
/// and `CurrentConditionsSection`, driven by engine wire payloads (`engine_health_result`
/// and `driver_traffic_split_result`) or an optional engine-emitted JSON `--fixture`.
@MainActor
enum EngineHealthBannerComponentScene {
    static let defaultSize = CGSize(width: 880, height: 640)

    static let supportedStates = [
        "active-banner",
        "traffic-off-legacy",
        "traffic-off-cleared",
        "independent-path-preserved",
    ]

    static let scene = ComponentCaptureScene(
        name: "engine-health-banner",
        summary: "Startup failure banner, Driver Traffic levels, and Current Conditions across traffic-off lifecycle",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            AnyView(try makeView(context: context))
        }
    )

    private static let fixedNowSeconds = 1_797_940_000

    static func makeView(context: ComponentCaptureContext) throws -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.featureFlags = [
            FeatureFlag(
                name: "driver_traffic_levels",
                description: "",
                category: "dispatch",
                defaultEnabled: true,
                enabled: true,
                capabilityPresent: true
            ),
        ]

        if let fixturePath = context.fixtureFile {
            let data = try Data(contentsOf: URL(fileURLWithPath: fixturePath))
            let raw = try JSONSerialization.jsonObject(with: data) as? [String: Any] ?? [:]
            applyWireSnapshot(raw, to: model)
        } else {
            applyBuiltInState(context.state ?? "active-banner", to: model)
        }

        return VStack(spacing: 0) {
            if !model.bannerHealthIssues.isEmpty {
                EngineHealthBanner(
                    issues: model.bannerHealthIssues,
                    onUnpauseDispatch: { model.resumeDispatch() }
                )
            }
            Form {
                Section("Driver Traffic") {
                    DriverTrafficLevelsControl()
                }
                CurrentConditionsSection(
                    conditions: model.engineConditions,
                    enabled: model.engineConditionsEnabled
                )
            }
            .formStyle(.grouped)
        }
        .environmentObject(model)
        .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func applyWireSnapshot(_ snapshot: [String: Any], to model: ChatViewModel) {
        if let traffic = snapshot["traffic"] as? [String: Any] {
            let rawSplit = traffic["split"] as? [String: Any] ?? [:]
            let split = DriverTrafficSplit.decode(rawSplit) ?? .engineDefault
            let routing = DriverEffectiveRouting.decode(from: traffic)
            let levels = DriverTrafficLevelsStatus.decode(from: traffic)
            model.applyEventForTest(.driverTrafficSplitResult(
                split: split,
                routing: routing,
                levels: levels,
                requestId: nil
            ))
        }
        if let report = snapshot["report"] as? [String: Any] {
            let apiKeyPresent = (report["anthropic_api_key_present"] as? NSNumber)?.boolValue ?? true
            let rawIssues = report["issues"] as? [[String: Any]] ?? []
            let issues: [EngineHealthIssue] = rawIssues.compactMap { item in
                guard let kind = item["kind"] as? String,
                      let severity = item["severity"] as? String,
                      let title = item["title"] as? String,
                      let body = item["body"] as? String
                else {
                    return nil
                }
                return EngineHealthIssue(kind: kind, severity: severity, title: title, body: body)
            }
            let rawConditions = report["conditions"] as? [[String: Any]] ?? []
            let conditions = rawConditions.compactMap(EngineCondition.decode)
            let enabled = EngineClient.optionalBool(from: report, key: "conditions_enabled") ?? true
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: apiKeyPresent,
                issues: issues,
                conditions: conditions,
                conditionsEnabled: enabled
            ))
        }
    }

    private static func applyBuiltInState(_ state: String, to model: ChatViewModel) {
        let bedrockOnSplit = DriverTrafficSplit(
            grok: 60, claude: 0, codex: 5, agy: 15, agy3p: 15, kiro: 0, bedrock: 5
        )
        let bedrockOnLevels = DriverTrafficLevels(
            claude: .off, codex: .aLittle, grok: .aLot, agy: .normal,
            agy3p: .normal, kiro: .off, bedrock: .aLittle
        )
        let bedrockOffSplit = DriverTrafficSplit(
            grok: 63, claude: 0, codex: 5, agy: 16, agy3p: 16, kiro: 0, bedrock: 0
        )
        let bedrockOffLevels = DriverTrafficLevels(
            claude: .off, codex: .aLittle, grok: .aLot, agy: .normal,
            agy3p: .normal, kiro: .off, bedrock: .off
        )
        let codexOffSplit = DriverTrafficSplit(
            grok: 66, claude: 0, codex: 0, agy: 17, agy3p: 17, kiro: 0, bedrock: 0
        )
        let codexOffLevels = DriverTrafficLevels(
            claude: .off, codex: .off, grok: .aLot, agy: .normal,
            agy3p: .normal, kiro: .off, bedrock: .off
        )

        let bedrockIssue = EngineHealthIssue(
            kind: "pre_start_spawn_failure_streak",
            severity: "error",
            title: "bedrock standard workers are failing to start: 2 consecutive failures, none succeeded (first 4 minutes ago)",
            body: """
            Latest error (1 minute ago, execution exec_18f3909536a50880_ea4):
            opencode acp exited before initial session handshake (status 1)

            Every bedrock standard spawn since the first failure 4 minutes ago has failed during spawn or \
            spawn confirmation (no worker started its first turn). This alert updates on each further failure \
            and clears itself on the next successful bedrock standard spawn. Dispatch is not paused by it. \
            Each failed execution also has its own `spawn_failed` entry in its dispatch event log.
            """
        )
        let bedrockCondition = EngineCondition(
            kind: "driver_spawn_failure_streak",
            scopeKind: "driver",
            scopeTarget: "bedrock",
            sinceEpochS: fixedNowSeconds - 240,
            lastSeenEpochS: fixedNowSeconds - 60,
            evidence: "standard: 2 consecutive pre-start failures (latest exec_18f3909536a50880_ea4): "
                + "opencode acp exited before initial session handshake (status 1)",
            recommendedHandling: "Workers on this driver are failing before their first turn. Do not repeatedly "
                + "restart or re-dispatch items onto the failing spawn path; hold affected items until a spawn "
                + "succeeds, and escalate once if host or CLI repair is needed."
        )
        let codexGuideIssue = EngineHealthIssue(
            kind: "pre_start_spawn_failure_streak",
            severity: "error",
            title: "codex review-guide workers are failing to start: 2 consecutive failures, none succeeded (first 5 minutes ago)",
            body: """
            Latest error (1 minute ago, execution exec_guide_2):
            codex hook-trust gate refused the spawn: hooks/list returned no hook entries

            Every codex review-guide spawn since the first failure 5 minutes ago has failed during spawn or \
            spawn confirmation (no worker started its first turn). This alert updates on each further failure \
            and clears itself on the next successful codex review-guide spawn. Dispatch is not paused by it.
            """
        )
        let codexGuideCondition = EngineCondition(
            kind: "driver_spawn_failure_streak",
            scopeKind: "driver",
            scopeTarget: "codex",
            sinceEpochS: fixedNowSeconds - 300,
            lastSeenEpochS: fixedNowSeconds - 60,
            evidence: "review-guide: 2 consecutive pre-start failures (latest exec_guide_2): "
                + "codex hook-trust gate refused the spawn: hooks/list returned no hook entries",
            recommendedHandling: "Workers on this driver are failing before their first turn. Do not repeatedly "
                + "restart or re-dispatch items onto the failing spawn path; hold affected items until a spawn "
                + "succeeds, and escalate once if host or CLI repair is needed."
        )

        switch state {
        case "traffic-off-legacy":
            model.applyEventForTest(.driverTrafficSplitResult(
                split: bedrockOffSplit,
                routing: DriverEffectiveRouting(effective: bedrockOffSplit, exclusions: [], allUnavailable: false),
                levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: bedrockOffLevels, preview: false)
            ))
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [bedrockIssue],
                conditions: [bedrockCondition],
                conditionsEnabled: true
            ))
        case "traffic-off-cleared":
            model.applyEventForTest(.driverTrafficSplitResult(
                split: bedrockOffSplit,
                routing: DriverEffectiveRouting(effective: bedrockOffSplit, exclusions: [], allUnavailable: false),
                levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: bedrockOffLevels, preview: false)
            ))
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [],
                conditions: [],
                conditionsEnabled: true
            ))
        case "independent-path-preserved":
            model.applyEventForTest(.driverTrafficSplitResult(
                split: codexOffSplit,
                routing: DriverEffectiveRouting(effective: codexOffSplit, exclusions: [], allUnavailable: false),
                levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: codexOffLevels, preview: false)
            ))
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [codexGuideIssue],
                conditions: [codexGuideCondition],
                conditionsEnabled: true
            ))
        default:
            model.applyEventForTest(.driverTrafficSplitResult(
                split: bedrockOnSplit,
                routing: DriverEffectiveRouting(effective: bedrockOnSplit, exclusions: [], allUnavailable: false),
                levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: bedrockOnLevels, preview: false)
            ))
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [bedrockIssue],
                conditions: [bedrockCondition],
                conditionsEnabled: true
            ))
        }
    }
}
