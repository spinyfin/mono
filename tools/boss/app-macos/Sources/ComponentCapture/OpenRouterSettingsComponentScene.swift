import SwiftUI

/// The Engine Settings surfaces for OpenRouter, fed the wire shape of
/// `driver_traffic_split_result`. The payload goes through the production
/// decoder. Each state lays its variants out side by side.
@MainActor
enum OpenRouterSettingsComponentScene {
    static let columnWidth: CGFloat = 520

    static let scene = ComponentCaptureScene(
        name: "openrouter-settings",
        summary: "Engine Settings OpenRouter share, weekly limit, workers and quota row",
        defaultSize: CGSize(width: columnWidth * 2, height: 1100),
        states: ["share-on", "limits", "limits-other", "quota", "workers"],
        makeView: { context in AnyView(makeView(state: context.state ?? "share-on", size: context.size)) }
    )

    /// One column of a render: what the engine reports, and what the app knows.
    private struct Variant {
        var title: String
        var budget: [String: Any]
        var keyStored = true
        var disabledFlags: [String] = []
    }

    private static func budget(
        limit: Int = 10, spent: Any = 3_420_000, estimated: Int = 0, reserved: Int = 0,
        unmeasured: Int = 0, state: String = "ok", reason: String? = nil
    ) -> [String: Any] {
        var budget: [String: Any] = [
            "limit_usd": limit,
            "spent_microusd": spent,
            "estimated_microusd": estimated,
            "reserved_microusd": reserved,
            "unmeasured_runs": unmeasured,
            "spend_incomplete": state == "unavailable",
            "token_usage": [
                "total_tokens": 52_800_000,
                "cached_tokens": 50_100_000,
                "runs_without_tokens": unmeasured,
            ],
            "state": state,
            "held": state == "limit_reached" || state == "unavailable",
            // Monday 2027-01-04, 00:00 UTC.
            "resets_at_epoch_s": 1_799_020_800,
        ]
        budget["reason"] = reason
        return budget
    }

    private static let reset = "resets 2027-01-04T00:00:00Z"

    private static var okay: Variant { Variant(title: "Spend low", budget: budget()) }

    private static var limitVariants: [Variant] {
        [
            okay,
            Variant(
                title: "Near the limit",
                budget: budget(
                    spent: 9_180_000, state: "near_limit",
                    reason: "OpenRouter spend is at 91% of the weekly dollar limit "
                        + "($9.18 / $10.00 in OpenRouter-reported usage; \(reset)).")),
            Variant(
                title: "Over the limit",
                budget: budget(
                    spent: 10_400_000, state: "limit_reached",
                    reason: "OpenRouter weekly dollar limit reached "
                        + "($10.40 / $10.00 in OpenRouter-reported usage; \(reset)).")),
            Variant(
                title: "Limit 0",
                budget: budget(
                    limit: 0, spent: 0, state: "limit_reached",
                    reason: "OpenRouter weekly dollar limit is $0.00 (no new OpenRouter launches allowed; "
                        + "$0.00 in OpenRouter-reported usage this week; \(reset)).")),
        ]
    }

    private static var otherVariants: [Variant] {
        [
            Variant(
                title: "Spend partly estimated",
                budget: budget(spent: 6_150_000, estimated: 750_000, reserved: 500_000, unmeasured: 1)),
            Variant(
                title: "Spend unavailable",
                budget: budget(
                    spent: NSNull(), state: "unavailable",
                    reason: "Cannot establish OpenRouter weekly spend: the usage ledger could not be read. "
                        + "Failing closed.")),
            Variant(title: "No OpenRouter key set", budget: budget(spent: 0), keyStored: false),
            Variant(
                title: "Both switches off", budget: budget(),
                disabledFlags: ["openrouter_weekly_budget", "openrouter_traffic_allocation"]),
        ]
    }

    private static func model(_ variant: Variant) -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.featureFlags = variant.disabledFlags.map { name in
            FeatureFlag(
                name: name, description: "", category: "dispatch",
                defaultEnabled: true, enabled: false, capabilityPresent: true)
        }
        let split: [String: Any] = [
            "grok": 40, "claude": 20, "codex": 20, "agy": 0, "bedrock": 5, "openrouter": 15,
        ]
        model.driverTrafficSplit = DriverTrafficSplit.decode(split) ?? model.driverTrafficSplit
        model.driverTrafficLevels = DriverTrafficLevelsStatus(
            custom: false, lastOn: nil,
            levels: DriverTrafficLevels(
                claude: .aLittle, codex: .aLittle, grok: .normal, agy: .off,
                agy3p: .off, kiro: .off, bedrock: .aLittle, openrouter: .aLittle),
            preview: false)
        model.driverTrafficLevelsKnown = true
        model.driverEffectiveRouting = DriverEffectiveRouting.decode(from: [
            "effective": split,
            "openrouter_max_workers": ["max_workers": 2, "upper_bound": 8],
            "openrouter_budget": variant.budget,
        ])
        model.openRouterKeyStored = variant.keyStored
        return model
    }

    static func makeView(state: String, size: CGSize) -> some View {
        Group {
            switch state {
            case "limits": controlColumns(limitVariants)
            case "limits-other": controlColumns(otherVariants)
            case "quota": quotaColumns()
            case "workers": workersColumn()
            default: shareColumns()
            }
        }
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func column(_ title: String, model: ChatViewModel, @ViewBuilder content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(title)
                .font(.headline)
                .padding([.top, .horizontal], 16)
            Form { content() }
                .formStyle(.grouped)
                .environmentObject(model)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// The maximum-workers stepper and its overflow caption, isolated.
    private static func workersColumn() -> some View {
        column("Maximum workers", model: model(okay)) {
            Section("Driver Traffic") {
                OpenRouterControls()
            }
        }
    }

    /// Both Driver Traffic views with OpenRouter taking a share.
    private static func shareColumns() -> some View {
        HStack(alignment: .top, spacing: 0) {
            column("Levels view", model: model(okay)) {
                Section("Driver Traffic") {
                    DriverTrafficLevelsControl()
                }
            }
            column("Percentage view", model: model(okay)) {
                Section("Driver Traffic") {
                    DriverTrafficSplitRow()
                }
            }
        }
    }

    /// Two rows of two, so each variant keeps a readable width.
    private static func controlColumns(_ variants: [Variant]) -> some View {
        VStack(spacing: 0) {
            ForEach([0, 2], id: \.self) { start in
                HStack(alignment: .top, spacing: 0) {
                    ForEach(variants[start..<start + 2], id: \.title) { variant in
                        controlColumn(variant)
                    }
                }
            }
        }
    }

    private static func controlColumn(_ variant: Variant) -> some View {
        let variantModel = model(variant)
        return column(variant.title, model: variantModel) {
            Section("Driver Traffic") {
                if !variantModel.isOpenRouterTrafficAllocationEnabled {
                    OpenRouterShareNote()
                }
                OpenRouterControls()
            }
        }
    }

    private static func quotaColumns() -> some View {
        let variants = [
            okay,
            limitVariants[1],
            limitVariants[2],
            limitVariants[3],
            otherVariants[0],
            otherVariants[1],
        ]
        return VStack(spacing: 0) {
            ForEach([0, 2, 4], id: \.self) { start in
                HStack(alignment: .top, spacing: 0) {
                    ForEach(variants[start..<start + 2], id: \.title) { variant in
                        quotaColumn(variant)
                    }
                }
            }
        }
    }

    private static func quotaColumn(_ variant: Variant) -> some View {
        let variantModel = model(variant)
        return column(variant.title, model: variantModel) {
            DriverQuotaSection()
        }
    }
}
