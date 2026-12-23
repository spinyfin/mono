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

    struct ID: Hashable, Sendable {
        var series: Series
        var startEpochS: Int64
    }

    var series: Series { Series(driver: driver, limitId: limitId, window: window) }
    var id: ID { ID(series: series, startEpochS: startEpochS) }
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

enum UsageQuotaMarker: Equatable {
    case none, unknown, reset, gap, resetAndGap

    static func of(_ bucket: UsageQuotaBucket) -> Self {
        switch (bucket.hasGap, bucket.crossedReset) {
        case (true, true): return .resetAndGap
        case (true, false): return .gap
        case (false, true): return .reset
        case (false, false): return bucket.usedPercentChange == nil ? .unknown : .none
        }
    }

    var annotation: String? {
        switch self {
        case .none, .unknown: return nil
        case .reset: return "↻"
        case .gap: return "×"
        case .resetAndGap: return "↻×"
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

    func matching(driver: String?, limitId: String?) -> UsageQuotaBucket.Series? {
        series.first { $0.driver == driver && $0.limitId == limitId }?.series
            ?? series.first { $0.driver == driver }?.series
    }

    static func change(_ bucket: UsageQuotaBucket) -> String {
        let flags: String?
        switch (bucket.hasGap, bucket.crossedReset) {
        case (true, true): flags = "reset and snapshot gap"
        case (true, false): flags = "snapshot gap"
        case (false, true): flags = "reset"
        case (false, false): flags = nil
        }
        if let value = bucket.usedPercentChange {
            let amount = String(format: "%+.2f pp", value)
            return flags.map { "\(amount) · \($0)" } ?? amount
        }
        if bucket.hasGap { return bucket.crossedReset ? "Reset · snapshot gap" : "Snapshot gap · unknown" }
        if bucket.crossedReset { return "Reset · change unknown" }
        return "Unknown · needs two snapshots"
    }

    static func tokens(_ value: Int64?) -> String {
        guard let value else { return "unknown" }
        return TokenUsageFormatter.grouped(value)
    }

    static func gapCaption(maxGapSeconds: Int64?) -> String {
        let seconds = maxGapSeconds ?? 1_800
        if seconds % 60 == 0 { return "\(seconds / 60) minutes" }
        return "\(seconds) seconds"
    }

    /// What the bucket caption adds about where buckets begin. Day buckets
    /// follow the report's time zone; week and month buckets are cut on UTC
    /// boundaries, so name the local time the latest one began.
    static func boundaryCaption(
        width: UsageBucketWidth, reportTimeZone: String?, latestStartEpochS: Int64?,
        now: Date = Date(), calendar: Calendar = .current
    ) -> String {
        switch width {
        case .hour:
            return ""
        case .day:
            return " (\(reportTimeZone ?? "UTC"))"
        case .week, .month:
            guard let start = latestStartEpochS.flatMap({ FriendlyDate.parse(epochSeconds: $0) }) else { return "" }
            let began = FriendlyDate.format(start, now: now, calendar: calendar, includeTodayLabel: true)
            return " (\(width.label)s are not aligned to local midnight; the latest began \(began) your time)"
        }
    }

    static func retentionCaption(days: Int64?) -> String {
        let days = days ?? 30
        return days == 1 ? "1 day" : "\(days) days"
    }
}
