import Foundation

/// The OpenRouter maximum workers setting on `driver_traffic_split_result`.
/// The engine owns the range and enforces the limit. Absent from older engines.
struct OpenRouterMaxWorkersSetting: Equatable, Sendable {
    var maxWorkers: Int
    /// The largest value the engine accepts.
    var upperBound: Int

    var range: ClosedRange<Int> { 1...max(upperBound, 1) }

    static func decode(_ raw: [String: Any]) -> OpenRouterMaxWorkersSetting? {
        guard let maxWorkers = (raw["max_workers"] as? NSNumber)?.intValue,
              let upperBound = (raw["upper_bound"] as? NSNumber)?.intValue else {
            return nil
        }
        return OpenRouterMaxWorkersSetting(maxWorkers: maxWorkers, upperBound: upperBound)
    }
}

enum OpenRouterBudgetState: String, Equatable, Sendable {
    case ok
    case nearLimit = "near_limit"
    case limitReached = "limit_reached"
    case unavailable
}

/// Weekly OpenRouter dollar limit and spend snapshot on
/// `driver_traffic_split_result`. The engine computes every figure and the
/// state; this type only words them.
struct OpenRouterWeeklyBudgetStatus: Equatable, Sendable {
    var limitUsd: Int?
    var spentMicrousd: Int?
    /// The part of `spentMicrousd` estimated for responses with no cost.
    var estimatedMicrousd: Int?
    /// The part of `spentMicrousd` set aside for finished runs with no data.
    var reservedMicrousd: Int?
    var spendIncomplete: Bool = false
    var tokenUsage: DriverTokenUsage? = nil
    var state: OpenRouterBudgetState
    var reason: String? = nil
    var resetsAtEpochS: Int
    var unmeasuredRuns: Int = 0

    static func decode(_ raw: [String: Any]) -> OpenRouterWeeklyBudgetStatus? {
        guard let stateRaw = raw["state"] as? String,
              let state = OpenRouterBudgetState(rawValue: stateRaw),
              let resetsAtEpochS = (raw["resets_at_epoch_s"] as? NSNumber)?.intValue else {
            return nil
        }
        return OpenRouterWeeklyBudgetStatus(
            limitUsd: (raw["limit_usd"] as? NSNumber)?.intValue,
            spentMicrousd: (raw["spent_microusd"] as? NSNumber)?.intValue,
            estimatedMicrousd: (raw["estimated_microusd"] as? NSNumber)?.intValue,
            reservedMicrousd: (raw["reserved_microusd"] as? NSNumber)?.intValue,
            spendIncomplete: (raw["spend_incomplete"] as? NSNumber)?.boolValue ?? false,
            tokenUsage: (raw["token_usage"] as? [String: Any]).flatMap(DriverTokenUsage.decode),
            state: state,
            reason: raw["reason"] as? String,
            resetsAtEpochS: resetsAtEpochS,
            unmeasuredRuns: (raw["unmeasured_runs"] as? NSNumber)?.intValue ?? 0
        )
    }
}
