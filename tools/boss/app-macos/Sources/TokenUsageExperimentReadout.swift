import Foundation

/// Engine-computed estimates. Clients only format these values.
struct ExperimentReadout: Codable, Equatable, Hashable, Sendable {
    var population: String
    var treatmentFamilies: UInt64
    var controlFamilies: UInt64
    var minPerArm: UInt64
    var unknownQualificationFamilies: UInt64
    var metrics: [ExperimentMetricEstimate]

    var title: String {
        population == "qualifying_families" ? "Qualifying families only" : "Whole families · every enrolled family"
    }
}

struct ExperimentMetricEstimate: Codable, Equatable, Hashable, Sendable {
    var metric: String
    var estimand: String
    var unit: String
    var treatmentN: UInt64
    var controlN: UInt64
    var treatment: Double?
    var control: Double?
    var difference: Double?
    var intervalLow: Double?
    var intervalHigh: Double?
    var verdict: String
    var reason: String?

    func verdictText(minPerArm: UInt64) -> String {
        guard treatmentN >= minPerArm, controlN >= minPerArm,
              intervalLow != nil, intervalHigh != nil else { return "not enough data" }
        switch verdict {
        case "treatment_better": return "treatment better"
        case "treatment_worse": return "treatment worse"
        case "no_clear_difference": return "no detectable difference"
        case "cannot_tell": return "cannot tell"
        default: return "not enough data"
        }
    }

    func formatted(_ value: Double?, signed: Bool = false) -> String {
        guard let value, value.isFinite else { return "unknown" }
        switch unit {
        case "proportion":
            return signed ? TokenUsageFormatter.signedPercentagePointDelta(value).text : TokenUsageFormatter.ratePercent(value).text
        case "usd":
            return signed ? TokenUsageFormatter.signedUsdDelta(value).text : TokenUsageFormatter.usdAmount(value)
        case "seconds":
            return signed ? TokenUsageFormatter.signedDurationSecondsDelta(value).text : TokenUsageFormatter.durationSeconds(value).text
        case "tokens":
            return signed ? TokenUsageFormatter.signedTokenDelta(value).text : TokenUsageFormatter.grouped(Int64(value.rounded()))
        default:
            return signed ? TokenUsageFormatter.signedAverageDelta(value).text : String(format: "%.2f", value)
        }
    }
}

struct ExperimentTiming: Codable, Equatable, Hashable, Sendable {
    var firstLaunchEpochS: Int64?
    var running: Bool
    var switchedOnEpochS: Int64?
    var switchedOnByEpochS: Int64?
    var stateChangedInWindow: Bool
}
