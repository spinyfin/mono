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
        "partial",
        "time-met",
        "requests-met",
        "at-threshold",
        "over-threshold",
        "at-maximum",
        "older-progress",
        "paused",
        "at-limit",
        "throttled",
        "old-throttle",
        "adaptive-off",
        "cap-disabled",
        "older-engine",
        "levels",
        "budget-near-limit",
        "budget-limit-reached",
        "budget-zero-limit",
        "budget-unavailable",
        "budget-credentials-hold",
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
            "limit": 1, "max_limit": 2, "occupancy": 0, "adaptive_enabled": true,
        ]
        if state != "older-engine" && state != "older-progress" {
            limit.merge([
                "probe_active_secs": 0, "probe_admitted_requests": 0, "probe_throttled_attempts": 0,
                "step_up_min_active_secs": 1800, "step_up_min_admitted_requests": 100,
                "step_up_max_throttled_bps": 500, "next_limit": 2,
            ]) { _, new in new }
        }
        var maximum: [String: Any] = ["max_workers": 2, "upper_bound": 8, "cap_enabled": true]
        var budget: [String: Any] = [
            "month_key": "2026-12",
            "limit_usd": 200,
            "spent_microusd": 42_150_000,
            "spend_incomplete": false,
            "token_usage": [
                "total_tokens": 48_200_000,
                "cached_tokens": 45_900_000,
                "runs_without_tokens": 2,
            ],
            "state": "ok",
            "held": false,
            "resets_at_epoch_s": now + 86_400 * 8,
        ]
        let openRouterBudget: [String: Any] = [
            "week_key": "2026-12-28",
            "limit_usd": 50,
            "spent_microusd": 5_060_000,
            "estimated_microusd": 0,
            "reserved_microusd": 0,
            "token_usage": [
                "total_tokens": 52_800_000,
                "cached_tokens": 50_100_000,
                "runs_without_tokens": 0,
            ],
            "state": "ok",
            "held": false,
            "resets_at_epoch_s": now + 86_400 * 3,
        ]
        switch state {
        case "partial", "paused":
            limit["probe_active_secs"] = 1081
            limit["probe_admitted_requests"] = 62
            limit["probe_throttled_attempts"] = 1
        case "time-met":
            limit["probe_active_secs"] = 1800
            limit["probe_admitted_requests"] = 62
        case "requests-met":
            limit["probe_active_secs"] = 1799
            limit["probe_admitted_requests"] = 100
        case "at-threshold", "over-threshold":
            limit["probe_admitted_requests"] = 95
            limit["probe_throttled_attempts"] = state == "at-threshold" ? 5 : 6
        case "at-maximum":
            limit["limit"] = 2
        case "at-limit":
            limit["occupancy"] = 1
        case "throttled", "old-throttle":
            limit["max_limit"] = 3
            maximum["max_workers"] = 3
            limit["occupancy"] = 2
            limit["last_signal_epoch_s"] = now - (state == "old-throttle" ? 86_400 : 300)
            limit["last_signal"] = "DriverThrottlingStorm: 6 of 8 Bedrock requests returned HTTP 429"
        case "adaptive-off":
            limit["max_limit"] = 3
            maximum["max_workers"] = 3
            limit["adaptive_enabled"] = false
        case "cap-disabled":
            maximum["cap_enabled"] = false
            payload["bedrock_max_workers"] = maximum
            payload["bedrock_budget"] = budget
            payload["openrouter_budget"] = openRouterBudget
            return payload
        case "older-engine":
            limit["max_limit"] = 1
            payload["bedrock_concurrency"] = limit
            return payload
        case "budget-near-limit":
            budget["spent_microusd"] = 185_500_000
            budget["state"] = "near_limit"
            budget["reason"] = "Bedrock spend is at 92% of the monthly dollar limit ($185.50 / $200.00 estimate at list price, not the AWS bill); resets 2026-12-31T23:00:00Z."
        case "budget-limit-reached", "budget-credentials-hold":
            budget["spent_microusd"] = 204_250_000
            budget["state"] = "limit_reached"
            budget["held"] = true
            budget["reason"] = "Bedrock monthly dollar limit reached ($204.25 / $200.00 estimate at list price, not the AWS bill); resets 2026-12-31T23:00:00Z."
        case "budget-zero-limit":
            budget["limit_usd"] = 0
            budget["spent_microusd"] = 0
            budget["state"] = "limit_reached"
            budget["held"] = true
            budget["reason"] = "Bedrock monthly dollar limit is $0.00 (no new Bedrock launches allowed; $0.00 estimated at list price, not the AWS bill, this month; resets 2026-12-31T23:00:00Z)."
        case "budget-unavailable":
            budget["spent_microusd"] = NSNull()
            budget["spend_incomplete"] = true
            budget["state"] = "unavailable"
            budget["held"] = true
            budget["reason"] = "Cannot establish Bedrock monthly spend: unpriced Bedrock model(s): unknown-bedrock-model. Failing closed until usage can be measured."
        default:
            break
        }
        if state != "older-progress" && state != "at-maximum" && state != "adaptive-off" {
            limit["progress_line"] = progressLine(state: state)
        }
        payload["bedrock_concurrency"] = limit
        payload["bedrock_max_workers"] = maximum
        payload["bedrock_budget"] = budget
        payload["openrouter_budget"] = openRouterBudget
        return payload
    }

    /// Fixture text for the sentence the engine sends.
    private static func progressLine(state: String) -> String {
        if state == "paused" {
            return "Progress toward the next increase is paused: Bedrock throttle telemetry "
                + "(bedrock_throttle_telemetry) is off."
        }
        let outcome: String
        switch state {
        case "partial": outcome = "Next increase, to 2: 12 more active minutes and 38 more requests."
        case "time-met": outcome = "Next increase, to 2: 38 more requests; active time requirement met."
        case "requests-met": outcome = "Next increase, to 2: 1 more active minute; request requirement met."
        case "at-threshold", "over-threshold":
            outcome = "Window progress: 30 more active minutes and 5 more requests. At this throttled share, "
                + "the completed window will restart instead of raising the limit."
        default: outcome = "Next increase, to 2: 30 more active minutes and 100 more requests."
        }
        let share: String
        switch state {
        case "partial": share = "1.59"
        case "at-threshold": share = "5"
        case "over-threshold": share = "5.94"
        default: share = "0"
        }
        return "\(outcome) Throttled so far: \(share)% (must stay under 5%). Minutes and requests count only "
            + "while the limit's worth of Bedrock workers are mid-turn."
    }

    /// The levels control is the default Driver Traffic variant; every other
    /// state renders the percentage rows.
    private static func showLevels(_ model: ChatViewModel) {
        model.driverTrafficLevels = DriverTrafficLevelsStatus(
            custom: false, lastOn: nil,
            levels: DriverTrafficLevels(
                claude: .normal, codex: .normal, grok: .off, agy: .off,
                agy3p: .off, kiro: .off, bedrock: .aLittle
            ),
            preview: false
        )
        model.driverTrafficLevelsKnown = true
    }

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.driverTrafficSplit = DriverTrafficSplit.decode(split) ?? model.driverTrafficSplit
        if state == "levels" {
            showLevels(model)
        }
        model.driverEffectiveRouting = DriverEffectiveRouting.decode(
            from: payload(state: state, now: Int(Date().timeIntervalSince1970))
        )
        // A held budget also reaches the Driver Quota card, as a dispatch status.
        // A credentials failure outranks it there.
        if state == "budget-credentials-hold" {
            model.driverQuota.dispatch = [
                DriverDispatchStatus(
                    driver: DriverSlug.bedrock.rawValue, state: .credentials,
                    explanation: "Sign in on the host. Authentication is checked automatically.",
                    untilEpochS: nil),
            ]
        } else if let budget = model.driverEffectiveRouting.bedrockBudget, budget.held {
            model.driverQuota.dispatch = [
                DriverDispatchStatus(
                    driver: DriverSlug.bedrock.rawValue, state: .billingLimit,
                    explanation: budget.reason ?? "", untilEpochS: budget.resetsAtEpochS),
            ]
        }
        return Form {
            Section("Driver Traffic") {
                if state == "levels" {
                    DriverTrafficLevelsControl()
                } else {
                    DriverTrafficSplitRow()
                }
                BedrockMonthlyBudgetControl()
            }
            DriverQuotaSection()
        }
        .formStyle(.grouped)
        .environmentObject(model)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
