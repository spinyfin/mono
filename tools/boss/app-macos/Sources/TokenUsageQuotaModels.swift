import Foundation

/// Engine figures only: the app selects a series and formats its values.
struct UsageQuotaBucket: Codable, Equatable, Hashable, Sendable, Identifiable {
    struct Window: Codable, Equatable, Hashable, Sendable {
        var kind: String
        var minutes: Int?

        var label: String {
            if kind == "weekly" { return "Weekly" }
            guard let minutes, minutes > 0 else { return "Unknown window" }
            return "\(minutes)-minute window"
        }
    }

    var driver: String
    var limitId: String?
    var limitLabel: String?
    var window: Window
    var startEpochS: Int64
    var usedPercentChange: Double?
    var crossedReset: Bool
    var hasGap: Bool
    var observedSeconds: Int64
    var inputTokens: Int64?
    var outputTokens: Int64?
    var cacheCreationTokens: Int64?
    var cacheReadTokens: Int64?

    struct Series: Hashable, Sendable {
        var driver: String
        var limitId: String?
        var window: Window
    }

    var series: Series { Series(driver: driver, limitId: limitId, window: window) }
    var id: String { "\(series)-\(startEpochS)" }
    var label: String { "\(driver) · \(limitLabel ?? window.label)" }

    func tokens(_ tokenClass: UsageTokenClass) -> Int64? {
        switch tokenClass {
        case .input: return inputTokens
        case .output: return outputTokens
        case .cacheWrite: return cacheCreationTokens
        case .cacheRead: return cacheReadTokens
        }
    }
}

struct UsageQuotaMapper {
    let buckets: [UsageQuotaBucket]

    var series: [UsageQuotaBucket] {
        var seen = Set<UsageQuotaBucket.Series>()
        return buckets.filter { seen.insert($0.series).inserted }
    }

    func selected(_ selection: UsageQuotaBucket.Series?) -> [UsageQuotaBucket] {
        guard let key = selection.flatMap({ selected in series.first { $0.series == selected }?.series })
            ?? series.first?.series else { return [] }
        return buckets.filter { $0.series == key }.sorted { $0.startEpochS < $1.startEpochS }
    }

    static func change(_ bucket: UsageQuotaBucket) -> String {
        if bucket.hasGap { return bucket.crossedReset ? "Reset · snapshot gap" : "Snapshot gap · unknown" }
        if bucket.crossedReset { return "Reset · change unknown" }
        guard let value = bucket.usedPercentChange else { return "Unknown · needs two snapshots" }
        return String(format: "%+.2f pp", value)
    }

    static func tokens(_ value: Int64?) -> String {
        guard let value else { return "unknown" }
        return value.formatted(.number)
    }
}
